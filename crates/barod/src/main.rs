#![forbid(unsafe_code)]

use std::path::PathBuf;

use baro_collectors::NativeCollector;
use baro_core::settings::DaemonSettings;
use baro_core::sim::{SimCollector, SimScenario};
use barod::server::{DaemonConfig, DaemonServer, ShutdownHandle};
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

// REASON(2026-12-31): clap CLI flags map directly to independent boolean switches.
#[allow(clippy::struct_excessive_bools)]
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

    /// Path to the persistent 30-day SQLite WAL rollup database.
    #[arg(long, conflicts_with = "no_rollup_db")]
    rollup_db: Option<PathBuf>,

    /// Disable persistent SQLite rollup storage for this daemon instance.
    #[arg(long, conflicts_with = "rollup_db")]
    no_rollup_db: bool,

    /// Internal handoff marker used solely by Windows self-restart.
    #[arg(long, hide = true)]
    restart_handoff: bool,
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

struct SignalShutdownGuard {
    #[cfg(unix)]
    handle: signal_hook::iterator::Handle,
    #[cfg(unix)]
    thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(windows)]
    _console: baro_collectors::windows::ConsoleShutdownGuard,
}

impl SignalShutdownGuard {
    #[cfg(unix)]
    fn install(shutdown: ShutdownHandle) -> std::io::Result<Self> {
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::signal::SIGTERM,
            signal_hook::consts::signal::SIGINT,
        ])?;
        let handle = signals.handle();
        let thread = std::thread::Builder::new()
            .name(String::from("barod-signal"))
            .spawn(move || {
                if signals.forever().next().is_some() {
                    shutdown.request_shutdown();
                }
            })?;
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }

    #[cfg(windows)]
    fn install(shutdown: ShutdownHandle) -> std::io::Result<Self> {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let console = baro_collectors::windows::install_console_shutdown_handler(
            Box::new(move || shutdown.request_shutdown()),
            done,
        )?;
        Ok(Self { _console: console })
    }

    #[cfg(not(any(unix, windows)))]
    fn install(_shutdown: ShutdownHandle) -> std::io::Result<Self> {
        Ok(Self {})
    }
}

#[cfg(unix)]
impl Drop for SignalShutdownGuard {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn install_signal_guard(server: &DaemonServer) -> Option<SignalShutdownGuard> {
    match SignalShutdownGuard::install(server.shutdown_handle()) {
        Ok(guard) => Some(guard),
        Err(err) => {
            server.record_rollup_warning(&format!("OS signal shutdown handler unavailable: {err}"));
            None
        }
    }
}

struct PairTcpTargetGuard {
    client: barod::pairing::PairHelperClient,
    addr: std::net::SocketAddr,
    admin_target: Option<String>,
    restarting: bool,
}

impl Drop for PairTcpTargetGuard {
    fn drop(&mut self) {
        if self.restarting {
            return;
        }
        self.client.clear_barod_tcp_target(self.addr);
        if let Some(ref target) = self.admin_target {
            self.client.clear_barod_admin_target(target);
        }
    }
}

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

fn init_pair_loopback_bridge(
    server: &DaemonServer,
    existing_loopback: Option<std::net::SocketAddr>,
    admin_target: Option<String>,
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
    if let Some(ref target) = admin_target {
        let _ = pair_client.record_barod_admin_target(target);
    }
    let bg_client = pair_client.clone();
    let bg_admin = admin_target.clone();
    let _ = std::thread::Builder::new()
        .name(String::from("barod-pair-init"))
        .spawn(move || {
            let _ = bg_client.reconcile_helper_for_admin_target(addr, bg_admin.as_deref());
        });
    Some(PairTcpTargetGuard {
        client: pair_client,
        addr,
        admin_target,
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
    let config = DaemonConfig {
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
        let sim = SimCollector::with_scenario(7, cli.demo_scenario.into());
        Ok(DaemonServer::spawn_seeded(
            sim,
            config,
            effective.history_frames().min(120),
        )?)
    } else {
        Ok(DaemonServer::spawn(NativeCollector::new(), config)?)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Some(res) = maybe_proxy_stdio_unix(&cli) {
        return res;
    }

    let server = build_daemon_server(&cli)?;

    if cli.stdio {
        server.serve_stdio()?;
        return Ok(());
    }

    // Install OS signal handling BEFORE binding sockets or opening SQLite so any early
    // SIGTERM/SIGINT shuts down cleanly instead of aborting mid-startup.
    let signal_guard = install_signal_guard(&server);

    let mut accept_handles = Vec::new();
    let default_sock = barod::server::default_socket_path();
    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(barod::server::default_socket_path);
    let abs_sock_path = std::path::absolute(&sock_path).unwrap_or_else(|_| sock_path.clone());
    let mut owns_default_daemon = false;
    let mut loopback_pair_addr: Option<std::net::SocketAddr> = None;
    let mut admin_target: Option<String> = None;

    // Bind the primary local Unix socket FIRST so duplicate/losing daemons fail immediately
    // with AddrInUse before touching any shared pairing target file or helper process.
    #[cfg(unix)]
    if cli.tcp.is_none() || cli.socket.is_some() {
        accept_handles.push(server.serve_unix(&sock_path)?);
        if !cli.demo {
            let admin_sock = barod::server::admin_socket_path_for(&abs_sock_path);
            accept_handles.push(server.serve_admin_unix(&admin_sock)?);
            admin_target = Some(format!("unix:{}", admin_sock.display()));
        }
        owns_default_daemon = sock_path == default_sock;
    }

    if let Some(tcp_addr) = &cli.tcp {
        let (bound, handle) = server.serve_tcp(tcp_addr)?;
        if bound.ip().is_loopback() {
            loopback_pair_addr = Some(bound);
        }
        accept_handles.push(handle);
    }

    #[cfg(not(unix))]
    let pid_guard = if cli.tcp.is_none() {
        let (bound, handle) = bind_default_windows_tcp(
            &server,
            &barod::server::default_tcp_addr(),
            cli.restart_handoff,
        )?;
        if bound.ip().is_loopback() {
            loopback_pair_addr = Some(bound);
        }
        accept_handles.push(handle);
        owns_default_daemon = sock_path == default_sock;
        let auth_path = barod::server::local_auth_path_for(&abs_sock_path);
        let (_local_auth_addr, local_auth_handle) =
            server.serve_local_tcp_authenticated(&auth_path)?;
        accept_handles.push(local_auth_handle);
        PidFileGuard::write(&sock_path)
    } else {
        if cli.socket.is_some() {
            let auth_path = barod::server::local_auth_path_for(&abs_sock_path);
            let (_local_auth_addr, local_auth_handle) =
                server.serve_local_tcp_authenticated(&auth_path)?;
            accept_handles.push(local_auth_handle);
        }
        None
    };

    #[cfg(not(unix))]
    if !cli.demo && (cli.tcp.is_none() || cli.socket.is_some()) {
        let token_path = barod::server::admin_token_path_for(&abs_sock_path);
        let (admin_addr, admin_handle) = server.serve_admin_tcp_authenticated(&token_path)?;
        accept_handles.push(admin_handle);
        admin_target = Some(format!(
            "tcp-auth:{admin_addr};token_file={}",
            token_path.display()
        ));
    }

    attach_rollup_store_if_enabled(&cli, &server, owns_default_daemon, &mut accept_handles)?;

    let mut pair_target_guard = if !cli.demo && owns_default_daemon {
        init_pair_loopback_bridge(
            &server,
            loopback_pair_addr,
            admin_target,
            &mut accept_handles,
        )
    } else {
        None
    };

    #[cfg(not(unix))]
    let pid_opt = pid_guard;
    #[cfg(unix)]
    let pid_opt = ();
    join_and_maybe_restart(
        &cli,
        server,
        accept_handles,
        pair_target_guard.as_mut(),
        pid_opt,
        signal_guard,
    )
}

fn join_and_maybe_restart(
    cli: &Cli,
    server: DaemonServer,
    accept_handles: Vec<std::thread::JoinHandle<()>>,
    pair_target_guard: Option<&mut PairTcpTargetGuard>,
    #[cfg(not(unix))] pid_guard: Option<PidFileGuard>,
    #[cfg(unix)] pid_guard: (),
    signal_guard: Option<SignalShutdownGuard>,
) -> Result<(), Box<dyn std::error::Error>> {
    for h in accept_handles {
        let _ = h.join();
    }
    if server.take_restart_requested() {
        return handle_restart_after_join(cli, server, pair_target_guard, pid_guard, signal_guard);
    }
    drop(server);
    drop(signal_guard);
    Ok(())
}

fn maybe_proxy_stdio_unix(cli: &Cli) -> Option<Result<(), Box<dyn std::error::Error>>> {
    #[cfg(unix)]
    if cli.stdio && !cli.demo {
        let sock = cli
            .socket
            .clone()
            .unwrap_or_else(barod::server::default_socket_path);
        if let Ok(stream) = std::os::unix::net::UnixStream::connect(&sock) {
            return Some(barod::server::proxy_stdio_to_unix_stream(stream).map_err(Into::into));
        }
    }
    #[cfg(not(unix))]
    let _ = cli;
    None
}

fn attach_rollup_store_if_enabled(
    cli: &Cli,
    server: &DaemonServer,
    owns_default_daemon: bool,
    accept_handles: &mut Vec<std::thread::JoinHandle<()>>,
) -> Result<(), Box<dyn std::error::Error>> {
    if cli.demo
        || cli.stdio
        || cli.no_rollup_db
        || (!owns_default_daemon && cli.rollup_db.is_none())
    {
        return Ok(());
    }
    let db_path = cli
        .rollup_db
        .clone()
        .unwrap_or_else(barod::rollup_store::default_rollup_db_path);
    if let Err(err) = server.enable_rollup_store(db_path, barod::rollup_store::MAX_ROLLUP_DB_BYTES)
    {
        if cli.rollup_db.is_some() {
            server.shutdown();
            for h in accept_handles.drain(..) {
                let _ = h.join();
            }
            return Err(err.into());
        }
        // Implicit default DB failure must not stop live telemetry serving (especially under autostart).
        let msg = format!("Persistent rollup history disabled: {err}");
        server.record_rollup_warning(&msg);
    }
    Ok(())
}

fn handle_restart_after_join(
    cli: &Cli,
    server: DaemonServer,
    mut pair_target_guard: Option<&mut PairTcpTargetGuard>,
    #[cfg(not(unix))] pid_guard: Option<PidFileGuard>,
    #[cfg(unix)] _pid_guard: (),
    signal_guard: Option<SignalShutdownGuard>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(g) = pair_target_guard.as_deref_mut() {
        g.restarting = true;
    }
    drop(server);
    drop(signal_guard);
    #[cfg(not(unix))]
    drop(pid_guard);
    #[cfg(unix)]
    let res = exec_self_restart(cli);
    #[cfg(not(unix))]
    let res = spawn_windows_self_restart(cli);
    if let Err(err) = res {
        if let Some(g) = pair_target_guard {
            g.restarting = false;
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(not(unix))]
fn bind_default_windows_tcp(
    server: &DaemonServer,
    addr: &str,
    restart_handoff: bool,
) -> std::io::Result<(std::net::SocketAddr, std::thread::JoinHandle<()>)> {
    if !restart_handoff {
        return server.serve_tcp(addr);
    }
    for attempt in 0..40 {
        match server.serve_tcp(addr) {
            Ok(bound) => return Ok(bound),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && attempt < 39 => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(err) => return Err(err),
        }
    }
    server.serve_tcp(addr)
}

#[cfg(not(unix))]
fn spawn_windows_self_restart(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    // REASON(2026-12-24): Authorized remote restart spawns the replacement barod process strictly inside barod.
    #[allow(clippy::disallowed_types)]
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--restart-handoff");
    if let Some(ref sock) = cli.socket {
        cmd.arg("--socket").arg(sock);
    }
    if let Some(ref tcp) = cli.tcp {
        cmd.arg("--tcp").arg(tcp);
    }
    if let Some(ref db) = cli.rollup_db {
        cmd.arg("--rollup-db").arg(db);
    }
    if cli.no_rollup_db {
        cmd.arg("--no-rollup-db");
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
    #[cfg(windows)]
    let _child = barod::client::spawn_detached_windows_command(&mut cmd)?;
    #[cfg(not(windows))]
    let _child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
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
    if let Some(ref db) = cli.rollup_db {
        cmd.arg("--rollup-db").arg(db);
    }
    if cli.no_rollup_db {
        cmd.arg("--no-rollup-db");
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
