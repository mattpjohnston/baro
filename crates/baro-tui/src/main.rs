#![forbid(unsafe_code)]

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
use baro_core::markers::MarkerKind;
use baro_core::report::load_incident_report_file;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, Lens, SystemSnapshot};
use baro_tui::app::{AppState, LoopAction};
use baro_tui::report_cli::{
    ReportExportArgs, ReportMarkerArgs, run_report_export, run_report_inspect, run_report_marker,
};
use baro_tui::theme::{ThemeKind, ThemePalette, load_ghostty_theme_file};
use baro_tui::ui;
use barod::client::{
    MultiHostManager, PeerSpec, build_live_peer_plan, default_hosts_registry_path,
    ensure_local_daemon, fetch_latest_snapshot, load_host_registry, probe_endpoints,
    resolve_target_endpoints, save_host_registry, stop_local_daemon,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliLens {
    #[default]
    Auto,
    Agents,
    Ml,
    Gaming,
}

impl From<CliLens> for Lens {
    fn from(val: CliLens) -> Self {
        match val {
            CliLens::Auto => Self::Auto,
            CliLens::Agents => Self::Agents,
            CliLens::Ml => Self::MlCompute,
            CliLens::Gaming => Self::Gaming,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliMarkerKind {
    Start,
    Finish,
    Fail,
}

impl From<CliMarkerKind> for MarkerKind {
    fn from(val: CliMarkerKind) -> Self {
        match val {
            CliMarkerKind::Start => Self::Start,
            CliMarkerKind::Finish => Self::Finish,
            CliMarkerKind::Fail => Self::Fail,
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
    #[arg(long, value_enum)]
    demo_scenario: Option<CliScenario>,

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

    /// Optional NDJSON file of scoped task boundary markers for TUI inspection.
    #[arg(long)]
    markers_file: Option<PathBuf>,

    /// Open a saved redacted incident report offline in the TUI without connecting to a host.
    #[arg(long)]
    open_report: Option<PathBuf>,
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
    /// Export or inspect reproducible redacted incident reports and task markers.
    Report {
        #[command(subcommand)]
        action: ReportAction,
    },
}

#[derive(Debug, Subcommand)]
enum ReportAction {
    /// Export a versioned, strictly redacted incident report locally (never uploads automatically).
    Export {
        /// Use deterministic simulated telemetry instead of live counters or a daemon.
        #[arg(long, conflicts_with_all = ["host", "socket"])]
        demo: bool,
        /// Simulation scenario when `--demo` is enabled.
        #[arg(long, value_enum)]
        demo_scenario: Option<CliScenario>,
        /// Number of deterministic frames to preseed in `--demo` mode (1..=900).
        #[arg(long)]
        frames: Option<usize>,
        /// Saved peer label or endpoint URI (`unix://`, `tcp://`, `ssh://`).
        #[arg(short = 'S', long = "host", conflicts_with = "socket")]
        host: Option<String>,
        /// Explicit local `barod` Unix socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Inclusive window start timestamp in milliseconds.
        #[arg(long)]
        from_ms: Option<u64>,
        /// Inclusive window end timestamp in milliseconds.
        #[arg(long)]
        to_ms: Option<u64>,
        /// Target incident timestamp in milliseconds (defaults to peak spike or latest).
        #[arg(long)]
        at_ms: Option<u64>,
        /// Optional explicitly pinned baseline timestamp in milliseconds.
        #[arg(long)]
        baseline_ms: Option<u64>,
        /// Telemetry lens used for health and workload evaluation.
        #[arg(long, value_enum, default_value_t = CliLens::Auto)]
        lens: CliLens,
        /// Optional privacy-safe host alias (defaults to `host-1`).
        #[arg(long)]
        alias: Option<String>,
        /// Optional NDJSON file of scoped task boundary markers.
        #[arg(long)]
        markers: Option<PathBuf>,
        /// Write redacted JSON report atomically to a local file (`0o600` on Unix).
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Print canonical redacted JSON report to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Validate and inspect an offline redacted incident report file without original host access.
    Inspect {
        /// Path to the saved redacted incident report JSON file.
        path: PathBuf,
        /// Emit validated canonical JSON instead of readable summary text.
        #[arg(long)]
        json: bool,
    },
    /// Validate and emit one scoped task boundary marker JSON line (optional).
    Marker {
        #[arg(long)]
        producer: String,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        task_id: String,
        #[arg(long, value_enum)]
        kind: CliMarkerKind,
        #[arg(long)]
        timestamp_ms: u64,
        #[arg(long)]
        end_timestamp_ms: Option<u64>,
        #[arg(long)]
        summary: Option<String>,
        /// Explicitly mark summary text as approved for redacted report export.
        #[arg(long)]
        approve_export: bool,
        /// Safely append the validated JSON line to a local NDJSON markers file.
        #[arg(long)]
        append: Option<PathBuf>,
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
        reject_misplaced_top_level_flags(&cli)?;
        match cmd {
            Command::Hosts { action } => return handle_hosts_cmd(action),
            Command::Server { action } => return handle_server_cmd(action),
            Command::Report { action } => return handle_report_cmd(action),
        }
    }

    if cli.demo_scenario.is_some() && !cli.demo && !cli.demo_multi_host {
        return Err("--demo-scenario requires --demo".into());
    }

    let palette = load_palette(&cli)?;

    if let Some(report_path) = &cli.open_report {
        let report = load_incident_report_file(report_path)?;
        let mut state = AppState::with_palette(palette);
        state.open_offline_viewer(report, Some(report_path.clone()));
        return run_tui_offline_report(state);
    }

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
        let mut sim =
            SimCollector::with_scenario(7, cli.demo_scenario.unwrap_or(CliScenario::Ml).into());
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
        let mut state = AppState::with_history(preseed, palette);
        state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
        load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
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

    let mut state = AppState::with_peers(initial_slots, active_idx, palette);
    state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
    load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
    let manager = MultiHostManager::start(peer_specs);
    run_tui_multi(&manager, state)
}

fn run_live_multi(cli: &Cli, palette: ThemePalette) -> Result<(), Box<dyn std::error::Error>> {
    let registry = load_host_registry(&default_hosts_registry_path())?;
    let plan = build_live_peer_plan(
        cli.host.as_deref(),
        &cli.peers,
        !cli.no_autostart,
        cli.tick_ms,
        &registry,
    )?;
    let source_kind = if cli.no_autostart && cli.host.is_none() && cli.peers.is_empty() {
        baro_core::report::ReplaySourceKind::LocalCollector
    } else {
        baro_core::report::ReplaySourceKind::LiveDaemon
    };
    let mut state = AppState::with_peers(plan.initial_slots, plan.active_idx, palette);
    state.set_report_source_kind(source_kind);
    load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
    let manager = MultiHostManager::start(plan.specs);
    run_tui_multi(&manager, state)
}

fn load_optional_tui_markers(
    state: &mut AppState,
    path: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(p) = path {
        let _ = state.markers.attach_file(p.to_path_buf())?;
    }
    Ok(())
}

fn reject_misplaced_top_level_flags(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let misplaced = cli.demo
        || cli.demo_multi_host
        || cli.demo_scenario.is_some()
        || cli.host.is_some()
        || !cli.peers.is_empty()
        || cli.no_autostart
        || cli.once
        || cli.json
        || cli.markers_file.is_some()
        || cli.open_report.is_some();
    if misplaced {
        return Err(
            "source or output flags must follow the subcommand (for example: baro report export --demo --json)"
                .into(),
        );
    }
    Ok(())
}

fn handle_report_cmd(action: &ReportAction) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    match action {
        ReportAction::Export {
            demo,
            demo_scenario,
            frames,
            host,
            socket,
            from_ms,
            to_ms,
            at_ms,
            baseline_ms,
            lens,
            alias,
            markers,
            output,
            json,
        } => {
            if !*demo && (demo_scenario.is_some() || frames.is_some()) {
                return Err("--demo-scenario and --frames require --demo".into());
            }
            let args = ReportExportArgs {
                demo: *demo,
                demo_scenario: demo_scenario.unwrap_or(CliScenario::Ml).into(),
                demo_frames: frames.unwrap_or(120),
                host: host.clone(),
                socket: socket.clone(),
                from_ms: *from_ms,
                to_ms: *to_ms,
                at_ms: *at_ms,
                baseline_ms: *baseline_ms,
                lens: (*lens).into(),
                alias: alias.clone(),
                markers: markers.clone(),
                output: output.clone(),
                json: *json,
            };
            let _ = run_report_export(&args, &mut out)?;
            Ok(())
        }
        ReportAction::Inspect { path, json } => {
            let _ = run_report_inspect(path, *json, &mut out)?;
            Ok(())
        }
        ReportAction::Marker {
            producer,
            scope,
            task_id,
            kind,
            timestamp_ms,
            end_timestamp_ms,
            summary,
            approve_export,
            append,
        } => {
            let args = ReportMarkerArgs {
                producer: producer.clone(),
                scope: scope.clone(),
                task_id: task_id.clone(),
                kind: (*kind).into(),
                timestamp_ms: *timestamp_ms,
                end_timestamp_ms: *end_timestamp_ms,
                summary: summary.clone(),
                approve_export: *approve_export,
                append: append.clone(),
            };
            let _ = run_report_marker(&args, &mut out)?;
            Ok(())
        }
    }
}

fn run_tui_offline_report(mut state: AppState) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut needs_redraw = true;

    loop {
        if needs_redraw {
            terminal.draw(|frame| ui::render(frame, &state))?;
            needs_redraw = false;
        }
        if event::poll(Duration::from_millis(100))? {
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

fn load_palette(cli: &Cli) -> Result<ThemePalette, Box<dyn std::error::Error>> {
    if let Some(path) = &cli.theme_file {
        return Ok(load_ghostty_theme_file(path)?);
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
            let _ = state.refresh_markers_file();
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
    let marker_poll_interval = Duration::from_millis(250);
    let mut next_marker_poll = Instant::now() + marker_poll_interval;

    loop {
        let updates = manager.drain_updates();
        if !updates.is_empty() {
            for upd in updates {
                state.apply_peer_update(upd);
            }
            let _ = state.refresh_markers_file();
            next_marker_poll = Instant::now() + marker_poll_interval;
            needs_redraw = true;
        } else if Instant::now() >= next_marker_poll {
            if state.refresh_markers_file() {
                needs_redraw = true;
            }
            next_marker_poll = Instant::now() + marker_poll_interval;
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
        let (derived_label, eps) = barod::client::parse_peer_spec(
            "ssh://matt@linux-ml?bin=/usr/local/bin/barod",
            &registry,
        )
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
        let (alias, multi_eps) = barod::client::parse_peer_spec(
            "gpu=ssh://matt@linux-ml?bin=/opt/barod,tcp://10.0.0.5:47621",
            &registry,
        )
        .expect("aliased peer");
        assert_eq!(alias.as_str(), "gpu");
        assert_eq!(multi_eps.len(), 2);

        // M7: `-S tcp://linux-ml:47699` updates colliding registry entry endpoints instead of keeping port 47621.
        let cli = Cli::try_parse_from(["baro", "-S", "tcp://linux-ml:47699"]).expect("cli");
        let plan = build_live_peer_plan(
            cli.host.as_deref(),
            &cli.peers,
            !cli.no_autostart,
            cli.tick_ms,
            &registry,
        )
        .expect("specs");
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
