#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_os = "macos"))]
use std::thread;
#[cfg(not(target_os = "macos"))]
use std::time::{Duration, Instant};

use baro_core::sim::SimScenario;
#[cfg(not(target_os = "macos"))]
use baro_tray::NativeTrayHandle;
use baro_tray::launcher::{GuiLaunchConfig, GuiLauncher, resolve_gui_binary};
use baro_tray::lock::{TrayInstanceLock, default_tray_lock_path, is_tray_helper_running_at};
use baro_tray::model::{TrayEventQueue, TrayReadoutMode};
use baro_tray::runtime::{
    PreparedTelemetry, TrayPreparedInit, TrayState, TrayTelemetrySource, handle_tray_event,
};
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, ValueEnum};
use serde::Serialize;

#[cfg(not(target_os = "macos"))]
const MAX_WAIT_FOR_TRAY_SECS: u64 = 120;
#[cfg(not(target_os = "macos"))]
const TRAY_RETRY_INTERVAL: Duration = Duration::from_millis(250);
#[cfg(not(target_os = "macos"))]
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum ScenarioArg {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl ScenarioArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ml => "ml",
            Self::Agents => "agents",
            Self::Gaming => "gaming",
        }
    }
}

impl From<ScenarioArg> for SimScenario {
    fn from(value: ScenarioArg) -> Self {
        match value {
            ScenarioArg::Ml => Self::MlDataloader,
            ScenarioArg::Agents => Self::AgentsMemory,
            ScenarioArg::Gaming => Self::GamingStutter,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ThemeArg {
    Native,
    Dark,
    Daylight,
}

impl ThemeArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Dark => "dark",
            Self::Daylight => "daylight",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DensityArg {
    Comfortable,
    Compact,
}

impl DensityArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Compact => "compact",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum HudCornerArg {
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl HudCornerArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::TopRight => "top-right",
            Self::TopLeft => "top-left",
            Self::BottomRight => "bottom-right",
            Self::BottomLeft => "bottom-left",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    version,
    name = "baro-tray",
    about = "Lightweight non-GPU system tray and menu bar helper for Baro"
)]
// REASON(2026-12-31): Clap CLI options map directly to independent command-line switches.
#[allow(clippy::struct_excessive_bools)]
struct Cli {
    /// Target host label or endpoint URI (`unix://`, `tcp://`, `ssh://`) to preselect.
    #[arg(short = 'S', long = "host")]
    host: Option<String>,

    /// Additional peer host to include (`label=uri1,uri2`, plain URI, or configured label).
    #[arg(long = "peer")]
    peers: Vec<String>,

    /// Disable automatic startup of the local `barod` daemon.
    #[arg(long)]
    no_autostart: bool,

    /// Use deterministic simulated telemetry instead of live daemon counters.
    #[arg(long, conflicts_with_all = ["host", "peers"])]
    demo: bool,

    /// Populate three simulated hosts (`mbp-m4`, `linux-ml`, `win-gaming`).
    #[arg(long, conflicts_with = "peers")]
    demo_multi_host: bool,

    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, default_value_t = ScenarioArg::Ml)]
    demo_scenario: ScenarioArg,

    /// Polling interval in milliseconds forwarded to `baro-gui` when explicitly specified.
    #[arg(long, default_value_t = 1_000)]
    tick_ms: u64,

    /// Compact metric readout next to the menu bar icon (`off`, `cpu`, or `power`).
    #[arg(long, value_enum, default_value_t = TrayReadoutMode::Off)]
    tray_readout: TrayReadoutMode,

    /// Color theme forwarded to `baro-gui` when explicitly specified.
    #[arg(long, value_enum)]
    theme: Option<ThemeArg>,

    /// Workspace layout density forwarded to `baro-gui` when explicitly specified.
    #[arg(long, value_enum)]
    density: Option<DensityArg>,

    /// Corner anchor forwarded when launching `baro-gui --hud`.
    #[arg(long, value_enum)]
    hud_corner: Option<HudCornerArg>,

    /// Seconds to wait for an OS tray host before exiting (0 fails immediately if absent).
    #[arg(long, default_value_t = 0)]
    wait_for_tray_secs: u64,

    /// Probe whether a `baro-tray` helper is already running without registering a tray icon.
    #[arg(long)]
    status: bool,

    /// Emit machine-readable JSON for `--status`.
    #[arg(long, requires = "status")]
    json: bool,
}

#[derive(Debug, Serialize)]
struct TrayStatusReport {
    running: bool,
    lock_path: String,
    gui_binary: Option<String>,
}

fn build_gui_config(matches: &ArgMatches, cli: &Cli) -> GuiLaunchConfig {
    let explicit_tick =
        matches.value_source("tick_ms") == Some(clap::parser::ValueSource::CommandLine);
    let explicit_scenario =
        matches.value_source("demo_scenario") == Some(clap::parser::ValueSource::CommandLine);
    GuiLaunchConfig {
        demo: cli.demo,
        demo_multi_host: cli.demo_multi_host,
        demo_scenario: (cli.demo && explicit_scenario)
            .then(|| cli.demo_scenario.as_str().to_owned()),
        no_autostart: cli.no_autostart,
        host: cli.host.clone(),
        peers: cli.peers.clone(),
        tick_ms: explicit_tick.then_some(cli.tick_ms.max(100)),
        theme: cli.theme.map(|t| t.as_str().to_owned()),
        density: cli.density.map(|d| d.as_str().to_owned()),
        hud_corner: cli.hud_corner.map(|c| c.as_str().to_owned()),
    }
}

fn print_status(json: bool) -> i32 {
    let lock_path = default_tray_lock_path();
    let running = is_tray_helper_running_at(&lock_path);
    let gui_binary = resolve_gui_binary()
        .ok()
        .map(|path| path.display().to_string());
    if json {
        let report = TrayStatusReport {
            running,
            lock_path: lock_path.display().to_string(),
            gui_binary,
        };
        if let Ok(line) = serde_json::to_string(&report) {
            let _ = writeln!(std::io::stdout().lock(), "{line}");
        }
    } else {
        let state = if running { "running" } else { "not running" };
        let gui_label = gui_binary.as_deref().unwrap_or("missing");
        let _ = writeln!(
            std::io::stdout().lock(),
            "baro-tray: {state} (lock: {}, baro-gui: {gui_label})",
            lock_path.display()
        );
    }
    i32::from(!running)
}

#[cfg(not(target_os = "macos"))]
fn start_tray_with_wait(
    initial: &baro_tray::model::TraySnapshot,
    queue: &TrayEventQueue,
    wait_secs: u64,
    shutdown: &AtomicBool,
) -> Option<NativeTrayHandle> {
    let max_wait = Duration::from_secs(wait_secs.min(MAX_WAIT_FOR_TRAY_SECS));
    let deadline = Instant::now() + max_wait;
    loop {
        if let Some(handle) = NativeTrayHandle::start(initial.clone(), queue.clone()) {
            return Some(handle);
        }
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return None;
        }
        thread::sleep(TRAY_RETRY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(unix)]
fn install_shutdown_signals(shutdown: &Arc<AtomicBool>) -> Result<(), std::io::Error> {
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(shutdown))?;
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(shutdown))?;
    Ok(())
}

#[cfg(not(unix))]
// REASON(2026-12-31): Matches Unix fallible signature for signal handler registration.
#[allow(clippy::unnecessary_wraps)]
fn install_shutdown_signals(_shutdown: &Arc<AtomicBool>) -> Result<(), std::io::Error> {
    Ok(())
}

fn prepare_telemetry(cli: &Cli) -> Result<TrayPreparedInit, String> {
    if cli.demo_multi_host {
        PreparedTelemetry::prepare_demo_multi(cli.host.as_deref(), cli.tick_ms)
    } else if cli.demo {
        Ok(PreparedTelemetry::prepare_demo_single(
            SimScenario::from(cli.demo_scenario),
            cli.tick_ms,
        ))
    } else {
        PreparedTelemetry::prepare_live(
            cli.host.as_deref(),
            &cli.peers,
            !cli.no_autostart,
            cli.tick_ms,
        )
    }
}

#[cfg(not(target_os = "macos"))]
fn run_event_loop(
    initial: &baro_tray::model::TraySnapshot,
    queue: &TrayEventQueue,
    wait_secs: u64,
    shutdown: &AtomicBool,
    state: &mut TrayState,
    prepared: PreparedTelemetry,
    launcher: &mut GuiLauncher,
) -> Result<Option<TrayTelemetrySource>, String> {
    let Some(tray) = start_tray_with_wait(initial, queue, wait_secs, shutdown) else {
        return Err(String::from(
            "no system tray host available (start a StatusNotifierWatcher/panel or pass --wait-for-tray-secs)",
        ));
    };

    let mut source = prepared.start();
    let mut running = true;
    while running && !shutdown.load(Ordering::Acquire) {
        if let Some(ev) = queue.recv_timeout(EVENT_POLL_INTERVAL) {
            running = handle_tray_event(state, launcher, ev);
            while running && !shutdown.load(Ordering::Acquire) {
                let Some(extra) = queue.try_pop() else {
                    break;
                };
                running = handle_tray_event(state, launcher, extra);
            }
        }
        if launcher.poll_status() {
            state.set_hud_active(launcher.hud_active());
        }
        source.poll(state);
        if let Some(next) = state.take_changed_snapshot() {
            tray.update(next);
        }
    }

    drop(tray);
    Ok(Some(source))
}

#[cfg(target_os = "macos")]
fn run_event_loop(
    initial: &baro_tray::model::TraySnapshot,
    queue: &TrayEventQueue,
    _wait_secs: u64,
    shutdown: &AtomicBool,
    state: &mut TrayState,
    prepared: PreparedTelemetry,
    launcher: &mut GuiLauncher,
) -> Result<Option<TrayTelemetrySource>, String> {
    let mut prepared_opt = Some(prepared);
    let mut source_opt: Option<TrayTelemetrySource> = None;
    let started = baro_tray::run_macos_tray_app(initial.clone(), queue.clone(), |update| {
        if shutdown.load(Ordering::Acquire) {
            return false;
        }
        let source = source_opt.get_or_insert_with(|| {
            prepared_opt.take().map_or_else(
                || {
                    PreparedTelemetry::prepare_demo_single(SimScenario::MlDataloader, 1_000)
                        .0
                        .start()
                },
                PreparedTelemetry::start,
            )
        });
        let mut running = true;
        while running {
            let Some(ev) = queue.try_pop() else {
                break;
            };
            running = handle_tray_event(state, launcher, ev);
        }
        if !running {
            return false;
        }
        if launcher.poll_status() {
            state.set_hud_active(launcher.hud_active());
        }
        source.poll(state);
        if let Some(next) = state.take_changed_snapshot() {
            update(next);
        }
        true
    });
    if !started {
        return Err(String::from("failed to initialize macOS menu bar item"));
    }
    Ok(source_opt)
}

fn run_tray() -> Result<i32, String> {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).map_err(|err| err.to_string())?;
    if cli.status {
        return Ok(print_status(cli.json));
    }

    let lock =
        TrayInstanceLock::acquire(&default_tray_lock_path()).map_err(|err| err.to_string())?;
    let gui_bin = resolve_gui_binary().map_err(|err| err.to_string())?;
    let gui_cfg = build_gui_config(&matches, &cli);

    let shutdown = Arc::new(AtomicBool::new(false));
    install_shutdown_signals(&shutdown).map_err(|err| err.to_string())?;

    let (prepared, slots, active_idx) = prepare_telemetry(&cli)?;
    let mut state = TrayState::new(slots, active_idx, cli.tray_readout, true);
    let initial = state.build_snapshot();
    let queue = TrayEventQueue::new();
    let mut launcher = GuiLauncher::new(gui_bin, gui_cfg);

    let loop_res = run_event_loop(
        &initial,
        &queue,
        cli.wait_for_tray_secs,
        &shutdown,
        &mut state,
        prepared,
        &mut launcher,
    );

    launcher.stop_child_gracefully();
    queue.close();
    if let Ok(Some(source)) = &loop_res {
        source.signal_shutdown();
    }
    drop(lock);
    loop_res.map(|_| 0)
}

fn main() -> std::process::ExitCode {
    match run_tray() {
        Ok(code) => std::process::ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(err) => {
            let _ = writeln!(std::io::stderr().lock(), "baro-tray: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}
