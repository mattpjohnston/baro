#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use baro_collectors::NativeCollector;
use baro_core::collector::{Collector, HostSource, LocalHostSource};
use baro_core::hosts::{Endpoint, HostEntry, PeerStatus};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};
use baro_tui::app::{AppState, LoopAction};
use baro_tui::theme::{ThemeKind, ThemePalette, parse_ghostty_theme};
use baro_tui::ui;
use barod::client::{
    MultiHostManager, PeerSpec, default_hosts_registry_path, ensure_local_daemon,
    fetch_latest_snapshot, load_host_registry, probe_endpoints, save_host_registry,
    stop_local_daemon,
};
use barod::server::{default_socket_path, default_tcp_addr};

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
#[command(name = "baro", about = "Calm system & workload monitor")]
// REASON(2026-12-10): Clap CLI long flags mirror independent command-line switches rather than internal state.
#[allow(clippy::struct_excessive_bools)]
struct Cli {
    /// Subcommand for host registry or local daemon control.
    #[command(subcommand)]
    command: Option<Command>,

    /// Target host label or endpoint URI (`unix://`, `tcp://`, `ssh://`) to inspect or focus.
    #[arg(short = 'S', long = "host")]
    host: Option<String>,

    /// Additional peer host to include (`label=uri1,uri2`, plain URI, or configured label).
    #[arg(long = "peer")]
    peers: Vec<String>,

    /// Disable automatic startup of the local `barod` daemon.
    #[arg(long)]
    no_autostart: bool,

    /// Use deterministic simulated telemetry instead of live OS counters.
    #[arg(long)]
    demo: bool,

    /// Populate three simulated hosts (`ml-rig-01`, `mac-studio`, `gaming-pc`) in `--demo` mode.
    #[arg(long)]
    demo_multi_host: bool,

    /// Simulation scenario to preseed when `--demo` is enabled.
    #[arg(long, value_enum, default_value_t = CliScenario::Ml)]
    demo_scenario: CliScenario,

    /// Collect one snapshot and exit immediately.
    #[arg(long)]
    once: bool,

    /// Emit JSON snapshot to stdout (pair with --once).
    #[arg(long)]
    json: bool,

    /// Built-in color theme for the TUI.
    #[arg(long, value_enum, default_value_t = ThemeKind::Inherit)]
    theme: ThemeKind,

    /// Optional Ghostty color theme file overriding `--theme`.
    #[arg(long)]
    theme_file: Option<PathBuf>,

    /// Polling interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    tick_ms: u64,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage saved remote hosts in `hosts.json`.
    Hosts {
        #[command(subcommand)]
        action: HostsAction,
    },
    /// Manage the local `barod` telemetry daemon.
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
}

#[derive(Debug, Subcommand)]
enum HostsAction {
    /// List configured hosts and endpoint priority lists.
    List,
    /// Add or update a host entry.
    Add {
        label: String,
        #[arg(required = true)]
        endpoints: Vec<String>,
        #[arg(long)]
        icon: Option<String>,
    },
    /// Remove a saved host entry by label.
    Remove { label: String },
    /// Probe reachability, transport, RTT, and buffered history depth.
    Check { target: Option<String> },
}

#[derive(Debug, Subcommand)]
enum ServerAction {
    /// Start the local `barod` daemon in the background.
    Start {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Probe the local `barod` daemon status.
    Status {
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        tcp: Option<String>,
    },
    /// Stop the local `barod` daemon.
    Stop {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        // Construct guard before entering alternate screen so raw mode always unwinds on error.
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    if let Some(cmd) = &cli.command {
        match cmd {
            Command::Hosts { action } => return handle_hosts_cmd(action),
            Command::Server { action } => return handle_server_cmd(action),
        }
    }

    let palette = load_palette(&cli)?;

    if cli.demo_multi_host {
        return handle_demo_multi(&cli, palette);
    }

    if let Some(target) = &cli.host
        && cli.once
    {
        let registry = load_host_registry(&default_hosts_registry_path())?;
        let (_, endpoints) = resolve_target_endpoints(target, &registry)?;
        let snap = fetch_latest_snapshot(&endpoints)?;
        emit_once(&snap, cli.json)?;
        return Ok(());
    }

    if cli.demo {
        let mut sim = SimCollector::with_scenario(7, cli.demo_scenario.into());
        let preseed = sim.preseed_history(120);
        if cli.once {
            if let Some(last) = preseed.last() {
                emit_once(last, cli.json)?;
            }
            return Ok(());
        }
        let host_id = preseed
            .last()
            .map_or_else(HostId::localhost, |s| s.host.id.clone());
        let state = AppState::with_history(preseed, palette);
        return run_tui(
            LocalHostSource::new(host_id, sim),
            state,
            cli.tick_ms.max(100),
            false,
        );
    }

    if cli.once {
        // Two short samples give `--once` populated CPU/disk/network delta rates.
        let mut native = NativeCollector::new();
        let _ = native.collect()?;
        std::thread::sleep(Duration::from_millis(80));
        let snap = native.collect()?;
        emit_once(&snap, cli.json)?;
        return Ok(());
    }

    run_live_multi(&cli, palette)
}

fn handle_hosts_cmd(action: &HostsAction) -> Result<(), Box<dyn std::error::Error>> {
    let reg_path = default_hosts_registry_path();
    let mut registry = load_host_registry(&reg_path)?;
    let mut out = io::stdout().lock();

    match action {
        HostsAction::List => {
            if registry.list().is_empty() {
                writeln!(out, "No remote hosts configured ({})", reg_path.display())?;
                return Ok(());
            }
            for entry in registry.list() {
                let uris: Vec<String> = entry.endpoints.iter().map(ToString::to_string).collect();
                writeln!(out, "{}\t{}", entry.label.as_str(), uris.join(","))?;
            }
            Ok(())
        }
        HostsAction::Add {
            label,
            endpoints,
            icon,
        } => {
            let host_id = HostId::new(label)?;
            let mut parsed = Vec::with_capacity(endpoints.len());
            for raw in endpoints {
                parsed.push(Endpoint::parse(raw)?);
            }
            registry.upsert(HostEntry {
                label: host_id.clone(),
                endpoints: parsed,
                icon: icon.clone(),
            });
            save_host_registry(&reg_path, &registry)?;
            writeln!(
                out,
                "Saved host {} -> {}",
                host_id.as_str(),
                reg_path.display()
            )?;
            Ok(())
        }
        HostsAction::Remove { label } => {
            if !registry.remove(label) {
                return Err(format!("host `{label}` not found").into());
            }
            save_host_registry(&reg_path, &registry)?;
            writeln!(out, "Removed host {label}")?;
            Ok(())
        }
        HostsAction::Check { target } => check_hosts(target.as_deref(), &registry, &mut out),
    }
}

fn check_hosts(
    target: Option<&str>,
    registry: &baro_core::hosts::HostRegistry,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(raw) = target {
        let (label, endpoints) = resolve_target_endpoints(raw, registry)?;
        let probe = probe_endpoints(&endpoints)?;
        writeln!(
            out,
            "OK  {}  via {} ({}ms)  history {}/{}",
            label.as_str(),
            probe.transport,
            probe.rtt_ms,
            probe.history_len,
            probe.history_capacity
        )?;
        return Ok(());
    }

    if registry.list().is_empty() {
        writeln!(out, "No remote hosts configured.")?;
        return Ok(());
    }

    let mut failed = 0_usize;
    for entry in registry.list() {
        match probe_endpoints(&entry.endpoints) {
            Ok(probe) => writeln!(
                out,
                "OK  {}  via {} ({}ms)  history {}/{}",
                entry.label.as_str(),
                probe.transport,
                probe.rtt_ms,
                probe.history_len,
                probe.history_capacity
            )?,
            Err(err) => {
                failed += 1;
                writeln!(out, "ERR {}  {}", entry.label.as_str(), err)?;
            }
        }
    }
    if failed > 0 {
        return Err(format!("{failed} host probe(s) failed").into());
    }
    Ok(())
}

fn handle_server_cmd(action: &ServerAction) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    match action {
        ServerAction::Start { socket } => {
            let sock = socket.clone().unwrap_or_else(default_socket_path);
            ensure_local_daemon(&sock, true)?;
            #[cfg(unix)]
            let (probe_ep, desc) = (Endpoint::Unix(sock.clone()), sock.display().to_string());
            #[cfg(not(unix))]
            let (probe_ep, desc) = {
                let addr = default_tcp_addr();
                (Endpoint::parse(&format!("tcp://{addr}"))?, addr)
            };
            let probe = probe_endpoints(&[probe_ep])?;
            writeln!(
                out,
                "barod listening on {desc} (host={}, transport={}, history={}/{})",
                probe.host_id.as_str(),
                probe.transport,
                probe.history_len,
                probe.history_capacity
            )?;
            Ok(())
        }
        ServerAction::Status { socket, tcp } => {
            let endpoint = if let Some(raw_tcp) = tcp {
                let normalized = if raw_tcp.contains("://") {
                    raw_tcp.clone()
                } else {
                    format!("tcp://{raw_tcp}")
                };
                Endpoint::parse(&normalized)?
            } else if let Some(sock) = socket {
                Endpoint::Unix(sock.clone())
            } else if cfg!(unix) {
                Endpoint::Unix(default_socket_path())
            } else {
                Endpoint::parse(&format!("tcp://{}", default_tcp_addr()))?
            };
            let probe = probe_endpoints(&[endpoint])?;
            writeln!(
                out,
                "barod running: host={} transport={} rtt={}ms history={}/{}",
                probe.host_id.as_str(),
                probe.transport,
                probe.rtt_ms,
                probe.history_len,
                probe.history_capacity
            )?;
            Ok(())
        }
        ServerAction::Stop { socket } => {
            let sock = socket.clone().unwrap_or_else(default_socket_path);
            let pid = stop_local_daemon(&sock)?;
            writeln!(out, "Stopped barod (pid {pid})")?;
            Ok(())
        }
    }
}

fn handle_demo_multi(cli: &Cli, palette: ThemePalette) -> Result<(), Box<dyn std::error::Error>> {
    let tick_ms = cli.tick_ms.max(100);
    let specs_meta = [
        ("ml-rig-01", 7_u64, SimScenario::MlDataloader),
        ("mac-studio", 19_u64, SimScenario::AgentsMemory),
        ("gaming-pc", 31_u64, SimScenario::GamingStutter),
    ];
    let active_idx = cli
        .host
        .as_deref()
        .and_then(|target| specs_meta.iter().position(|(name, _, _)| *name == target))
        .unwrap_or(0);

    if cli.once {
        let (label, seed, scenario) = specs_meta.get(active_idx).copied().unwrap_or((
            "ml-rig-01",
            7_u64,
            SimScenario::MlDataloader,
        ));
        let mut sim = SimCollector::with_scenario(seed, scenario);
        let preseed = sim.preseed_history(120);
        if let Some(mut last) = preseed.into_iter().last() {
            last.host.id = HostId::new(label)?;
            emit_once(&last, cli.json)?;
        }
        return Ok(());
    }

    let mut initial_slots = Vec::with_capacity(specs_meta.len());
    let mut peer_specs = Vec::with_capacity(specs_meta.len());
    for (name, seed, scenario) in specs_meta {
        let label = HostId::new(name)?;
        initial_slots.push((label.clone(), PeerStatus::Local));
        peer_specs.push(PeerSpec::DemoSimulated {
            label,
            seed,
            scenario,
            preseed_count: 120,
            tick_ms,
        });
    }

    let state = AppState::with_peers(initial_slots, active_idx, palette);
    let manager = MultiHostManager::start(peer_specs);
    run_tui_multi(&manager, state)
}

struct LivePeerPlan {
    specs: Vec<PeerSpec>,
    initial_slots: Vec<(HostId, PeerStatus)>,
    active_idx: usize,
}

fn run_live_multi(cli: &Cli, palette: ThemePalette) -> Result<(), Box<dyn std::error::Error>> {
    let registry = load_host_registry(&default_hosts_registry_path())?;
    let plan = build_live_peer_specs(cli, &registry)?;
    let state = AppState::with_peers(plan.initial_slots, plan.active_idx, palette);
    let manager = MultiHostManager::start(plan.specs);
    run_tui_multi(&manager, state)
}

fn build_live_peer_specs(
    cli: &Cli,
    registry: &baro_core::hosts::HostRegistry,
) -> Result<LivePeerPlan, Box<dyn std::error::Error>> {
    let tick_ms = cli.tick_ms.max(100);
    let local_label = HostId::new("local")?;

    let mut labels: Vec<HostId> = vec![local_label.clone()];
    let mut specs: Vec<PeerSpec> = vec![PeerSpec::LocalDaemonOrFallback {
        label: local_label,
        socket_path: default_socket_path(),
        tcp_fallback: Some(format!("tcp://{}", default_tcp_addr())),
        autostart: !cli.no_autostart,
        tick_ms,
    }];
    let mut statuses: Vec<PeerStatus> = vec![PeerStatus::Local];

    for entry in registry.list() {
        upsert_peer_spec(
            &mut labels,
            &mut specs,
            &mut statuses,
            entry.label.clone(),
            entry.endpoints.clone(),
        );
    }

    for raw in &cli.peers {
        let (label, endpoints) = parse_peer_spec(raw, registry)?;
        upsert_peer_spec(&mut labels, &mut specs, &mut statuses, label, endpoints);
    }

    let active_idx = if let Some(target) = &cli.host {
        if target.contains("://") {
            let (label, endpoints) = resolve_target_endpoints(target, registry)?;
            upsert_peer_spec(
                &mut labels,
                &mut specs,
                &mut statuses,
                label.clone(),
                endpoints,
            );
            labels
                .iter()
                .position(|id| id == &label)
                .unwrap_or_else(|| specs.len().saturating_sub(1))
        } else if let Some(pos) = labels.iter().position(|id| id.as_str() == target) {
            pos
        } else {
            let (label, endpoints) = resolve_target_endpoints(target, registry)?;
            upsert_peer_spec(&mut labels, &mut specs, &mut statuses, label, endpoints);
            specs.len().saturating_sub(1)
        }
    } else {
        0
    };

    let initial_slots: Vec<(HostId, PeerStatus)> = labels.into_iter().zip(statuses).collect();
    Ok(LivePeerPlan {
        specs,
        initial_slots,
        active_idx,
    })
}

fn upsert_peer_spec(
    labels: &mut Vec<HostId>,
    specs: &mut Vec<PeerSpec>,
    statuses: &mut Vec<PeerStatus>,
    label: HostId,
    endpoints: Vec<Endpoint>,
) {
    if let Some(pos) = labels.iter().position(|id| id == &label) {
        if let Some(slot) = specs.get_mut(pos) {
            *slot = PeerSpec::Remote { label, endpoints };
        }
        if let Some(st) = statuses.get_mut(pos) {
            *st = PeerStatus::Connecting;
        }
    } else {
        labels.push(label.clone());
        specs.push(PeerSpec::Remote { label, endpoints });
        statuses.push(PeerStatus::Connecting);
    }
}

fn parse_peer_spec(
    raw: &str,
    registry: &baro_core::hosts::HostRegistry,
) -> Result<(HostId, Vec<Endpoint>), Box<dyn std::error::Error>> {
    if let Some((raw_label, rest)) = raw.split_once('=')
        && !raw_label.contains("://")
    {
        let label = HostId::new(raw_label)?;
        let mut endpoints = Vec::new();
        for part in rest.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                endpoints.push(Endpoint::parse(trimmed)?);
            }
        }
        if endpoints.is_empty() {
            return Err(format!("peer `{raw}` specifies no endpoints").into());
        }
        return Ok((label, endpoints));
    }
    resolve_target_endpoints(raw, registry)
}

fn resolve_target_endpoints(
    raw: &str,
    registry: &baro_core::hosts::HostRegistry,
) -> Result<(HostId, Vec<Endpoint>), Box<dyn std::error::Error>> {
    if let Some(entry) = registry.get(raw) {
        return Ok((entry.label.clone(), entry.endpoints.clone()));
    }
    if raw.contains("://") {
        let ep = Endpoint::parse(raw)?;
        let label = derive_label_from_endpoint(&ep)?;
        return Ok((label, vec![ep]));
    }
    Err(format!("unknown host `{raw}` (add via `baro hosts add` or pass a URI)").into())
}

fn derive_label_from_endpoint(endpoint: &Endpoint) -> Result<HostId, Box<dyn std::error::Error>> {
    let raw = match endpoint {
        Endpoint::Tcp { host, .. } => host.as_str(),
        Endpoint::Ssh { target, .. } => target.rsplit_once('@').map_or(target.as_str(), |(_, h)| h),
        Endpoint::Unix(path) => path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unix-peer"),
    };
    Ok(HostId::new(raw)?)
}

fn load_palette(cli: &Cli) -> Result<ThemePalette, Box<dyn std::error::Error>> {
    if let Some(path) = &cli.theme_file {
        let text = fs::read_to_string(path)?;
        let parsed = parse_ghostty_theme(&text)?;
        return Ok(parsed);
    }
    Ok(ThemePalette::from_kind(cli.theme))
}

fn emit_once(snapshot: &SystemSnapshot, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, snapshot)?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "baro {} ({}) CPU {:.0}% Mem used {:.0}% press {:.0}% GPUs {}",
            snapshot.host.id.as_str(),
            snapshot.host.os_name,
            snapshot.cpu.total_pct.value(),
            snapshot.memory.used_pct.value(),
            snapshot.memory.pressure_pct.value(),
            snapshot.gpus.len()
        )?;
    }
    Ok(())
}

fn run_tui(
    mut source: impl HostSource,
    mut state: AppState,
    tick_ms: u64,
    fast_first_delta: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let tick_rate = Duration::from_millis(tick_ms);
    let mut next_tick = Instant::now()
        + if fast_first_delta {
            Duration::from_millis(150)
        } else {
            tick_rate
        };
    let mut needs_redraw = true;

    loop {
        if needs_redraw {
            terminal.draw(|frame| ui::render(frame, &state))?;
            needs_redraw = false;
        }

        let timeout = next_tick.saturating_duration_since(Instant::now());
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(key) => match state.handle_key(key) {
                    LoopAction::Quit => break,
                    LoopAction::Redraw => needs_redraw = true,
                    LoopAction::Ignore => {}
                },
                Event::Resize(_, _) => needs_redraw = true,
                _ => {}
            }
        }

        if Instant::now() >= next_tick {
            match source.poll() {
                Ok(snap) => state.push_snapshot(snap),
                Err(err) => state.last_poll_error = Some(err.to_string()),
            }
            needs_redraw = true;
            next_tick = Instant::now() + tick_rate;
        }
    }

    Ok(())
}

fn run_tui_multi(
    manager: &MultiHostManager,
    mut state: AppState,
) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut needs_redraw = true;

    loop {
        let updates = manager.drain_updates();
        if !updates.is_empty() {
            for upd in updates {
                state.apply_peer_update(upd);
            }
            needs_redraw = true;
        }

        if needs_redraw {
            terminal.draw(|frame| ui::render(frame, &state))?;
            needs_redraw = false;
        }

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) => match state.handle_key(key) {
                    LoopAction::Quit => break,
                    LoopAction::Redraw => needs_redraw = true,
                    LoopAction::Ignore => {}
                },
                Event::Resize(_, _) => needs_redraw = true,
                _ => {}
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use baro_core::hosts::HostRegistry;

    use super::*;

    #[test]
    fn parse_peer_spec_preserves_ssh_bin_query_and_explicit_host_uri_overrides_collision() {
        let mut registry = HostRegistry::default();
        registry.upsert(HostEntry {
            label: HostId::new("linux-ml").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("linux-ml"),
                port: 47621,
            }],
            icon: None,
        });

        // H5: Plain ssh:// URI containing `?bin=` query param must not split on `=`.
        let (derived_label, eps) =
            parse_peer_spec("ssh://matt@linux-ml?bin=/usr/local/bin/barod", &registry)
                .expect("ssh bin uri");
        assert_eq!(derived_label.as_str(), "linux-ml");
        assert_eq!(
            eps,
            vec![Endpoint::Ssh {
                target: String::from("matt@linux-ml"),
                port: None,
                remote_bin: Some(String::from("/usr/local/bin/barod")),
            }]
        );

        // Aliased multi-endpoint `--peer label=uri1,uri2` works cleanly alongside `?bin=`.
        let (alias, multi_eps) = parse_peer_spec(
            "gpu=ssh://matt@linux-ml?bin=/opt/barod,tcp://10.0.0.5:47621",
            &registry,
        )
        .expect("aliased peer");
        assert_eq!(alias.as_str(), "gpu");
        assert_eq!(multi_eps.len(), 2);

        // M7: `-S tcp://linux-ml:47699` updates colliding registry entry endpoints instead of keeping port 47621.
        let cli = Cli::try_parse_from(["baro", "-S", "tcp://linux-ml:47699"]).expect("cli");
        let plan = build_live_peer_specs(&cli, &registry).expect("specs");
        assert_eq!(plan.active_idx, 1);
        assert!(matches!(
            plan.specs.get(plan.active_idx),
            Some(PeerSpec::Remote { endpoints, .. }) if endpoints == &vec![Endpoint::Tcp {
                host: String::from("linux-ml"),
                port: 47699,
            }]
        ));
    }
}
