#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod tray_display;

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use baro_core::handoff::{
    HandoffRequest, ShutdownReason, parse_handoff_uri, parse_handoff_uri_arg,
};
use baro_core::hosts::{HostRegistry, PeerStatus};
use baro_core::report::ReplaySourceKind;
use baro_core::sim::{DEMO_HOSTS, SimCollector, SimScenario, demo_host_index};
use baro_core::theme::{BaroThemeTokens, load_ghostty_theme_file};
use baro_core::types::HostId;
use baro_gui::actions::{
    CloseWindow, CycleHudCorner, CycleTrayReadout, GuiAction, QuitApp, ToggleHudOverlay,
    ToggleQuickGlance,
};
use baro_gui::handoff::{GuiDebugStateConfig, HandoffUrlQueue};
use baro_gui::hud::HudCorner;
use baro_gui::personalize::{
    CliPreferenceOverrides, ClientPreferencesInit, OpenPreferences, Personalization,
    system_reduce_motion,
};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode, main_window_titlebar_options};
use baro_gui::tray::{
    NativeTrayHandle, TrayEvent, TrayEventQueue, TrayMenuCommand, TrayReadoutMode, TraySnapshot,
    build_tray_snapshot,
};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use barod::client::{
    LivePeerPlan, LiveSessionConfig, MultiHostManager, default_hosts_registry_path,
    load_host_registry, load_lenses,
};
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use gpui::{
    AppContext as _, Bounds, Entity, KeyBinding, Menu, MenuItem, Subscription, WindowBounds,
    WindowHandle, WindowOptions, px, size,
};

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
#[command(
    version,
    name = "baro-gui",
    about = "Native GPU system & workload monitor"
)]
// REASON(2026-12-13): Clap CLI flags map directly to independent command-line switches.
#[allow(clippy::struct_excessive_bools)]
struct Cli {
    /// Optional `baro://` handoff URI (`baro://host/<alias>?...` or `baro://open?...`).
    #[arg(
        value_name = "BARO_URI",
        value_parser = parse_handoff_uri_arg,
        conflicts_with_all = ["host", "open_report"]
    )]
    handoff_uri: Option<String>,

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
    #[arg(long, conflicts_with_all = ["host", "peers"])]
    demo: bool,

    /// Populate three simulated hosts (`mbp-m4`, `linux-ml`, `win-gaming`).
    #[arg(long, conflicts_with = "peers")]
    demo_multi_host: bool,

    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, default_value_t = CliScenario::Ml)]
    demo_scenario: CliScenario,

    /// Color theme (`native`, `dark`, or `daylight`).
    #[arg(long, value_enum, default_value_t = GuiThemeMode::Native)]
    theme: GuiThemeMode,

    /// Optional Ghostty color theme file overriding `--theme`.
    #[arg(long)]
    theme_file: Option<PathBuf>,

    /// Workspace layout density (`comfortable` or `compact`).
    #[arg(long, value_enum, default_value_t = Density::Comfortable)]
    density: Density,

    /// Polling interval in milliseconds.
    #[arg(long, default_value_t = 1_000)]
    tick_ms: u64,

    /// Launch with the translucent Gaming HUD corner overlay open.
    #[arg(long)]
    hud: bool,

    /// Corner anchor for the Gaming HUD overlay.
    #[arg(long, value_enum, default_value_t = HudCorner::TopRight)]
    hud_corner: HudCorner,

    /// Disable native OS menu bar / system tray integration.
    #[arg(long)]
    no_tray: bool,

    /// Compact metric readout next to the menu bar icon (`off`, `cpu`, or `power`).
    #[arg(long, value_enum, default_value_t = TrayReadoutMode::Off)]
    tray_readout: TrayReadoutMode,

    /// Optional NDJSON file of scoped task boundary markers to overlay on the active host.
    #[arg(long)]
    markers_file: Option<PathBuf>,

    /// Reopen a saved redacted incident report offline without connecting to live hosts.
    #[arg(long)]
    open_report: Option<PathBuf>,

    /// Emit structured `baro.debug_state.v1` JSON after opening the initial window and exit cleanly.
    #[arg(long)]
    debug_state: bool,

    /// Optional file path for `--debug-state` JSON introspection (written atomically).
    #[arg(long, value_name = "PATH")]
    debug_state_out: Option<PathBuf>,

    /// Internal flag used by the Windows logon task to start `barod` without opening a window.
    #[arg(long, hide = true)]
    ensure_daemon: bool,

    /// Internal flag used by `baro-tray` to forward focus, HUD, host, and quit commands over stdin.
    #[arg(long, hide = true, conflicts_with_all = ["debug_state", "open_report"])]
    tray_control_stdin: bool,
}

fn load_custom_tokens(cli: &Cli) -> Result<Option<BaroThemeTokens>, Box<dyn std::error::Error>> {
    let Some(path) = &cli.theme_file else {
        return Ok(None);
    };
    Ok(Some(load_ghostty_theme_file(path)?))
}

enum LaunchSourcePlan {
    Live {
        plan: LivePeerPlan,
        session: LiveSessionConfig,
        initial_hosts: HostRegistry,
    },
    DemoMulti {
        hosts: Vec<SimCollector>,
        tick_ms: u64,
    },
    DemoSingle {
        sim: SimCollector,
        tick_ms: u64,
    },
    OfflineReport,
}

struct LaunchPlan {
    state: GuiState,
    source: LaunchSourcePlan,
    initial_handoff: Option<HandoffRequest>,
}

impl LaunchPlan {
    fn into_state_and_source(
        self,
    ) -> (
        GuiState,
        TelemetrySource,
        Option<(LiveSessionConfig, HostRegistry)>,
    ) {
        let mut live_meta = None;
        let source = match self.source {
            LaunchSourcePlan::Live {
                plan,
                session,
                initial_hosts,
            } => {
                live_meta = Some((session, initial_hosts));
                TelemetrySource::LiveMulti(MultiHostManager::start_plan(&plan))
            }
            LaunchSourcePlan::DemoMulti { hosts, tick_ms } => TelemetrySource::DemoMulti {
                hosts,
                tick_ms,
                last_tick: Instant::now(),
            },
            LaunchSourcePlan::DemoSingle { sim, tick_ms } => TelemetrySource::DemoSingle {
                sim,
                tick_ms,
                last_tick: Instant::now(),
            },
            LaunchSourcePlan::OfflineReport => TelemetrySource::OfflineReport,
        };
        (self.state, source, live_meta)
    }
}

fn build_launch_plan(
    cli: &Cli,
    registry: &HostRegistry,
    custom_tokens: Option<BaroThemeTokens>,
) -> Result<LaunchPlan, Box<dyn std::error::Error>> {
    if let Some(report_path) = &cli.open_report {
        let mut state = GuiState::with_peers(
            vec![(HostId::new("offline-report")?, PeerStatus::Local)],
            0,
            cli.theme,
            cli.density,
            custom_tokens,
        );
        state.hud_corner = cli.hud_corner;
        state.set_tray_readout(cli.tray_readout);
        state.open_offline_report_session(report_path)?;
        return Ok(LaunchPlan {
            state,
            source: LaunchSourcePlan::OfflineReport,
            initial_handoff: None,
        });
    }

    let initial_handoff = cli
        .handoff_uri
        .as_deref()
        .map(parse_handoff_uri)
        .transpose()?;
    let effective_host = cli
        .host
        .as_deref()
        .or_else(|| initial_handoff.as_ref().and_then(|req| req.host.as_deref()));

    let tick_ms = cli.tick_ms.max(100);
    if cli.demo_multi_host {
        let active_idx = demo_host_index(effective_host)?;
        let (mut slots, mut sims) = demo_multi_host_collectors();
        if let Some(target) = effective_host
            && let Some((label, _)) = slots.get_mut(active_idx)
        {
            *label = HostId::new(target.to_owned())?;
        }
        let mut state =
            GuiState::with_peers(slots, active_idx, cli.theme, cli.density, custom_tokens);
        state.hud_corner = cli.hud_corner;
        state.set_tray_readout(cli.tray_readout);
        state.set_report_source_kind(ReplaySourceKind::DemoSimulation);
        preseed_demo_multi(&mut state, &mut sims, 120);
        if let Some(markers_path) = &cli.markers_file {
            let _ = state.attach_markers_file(markers_path.clone())?;
        }
        return Ok(LaunchPlan {
            state,
            source: LaunchSourcePlan::DemoMulti {
                hosts: sims,
                tick_ms,
            },
            initial_handoff,
        });
    }

    if cli.demo {
        let (scenario, seed) = if let Some(alias) = effective_host {
            let idx = demo_host_index(Some(alias))?;
            DEMO_HOSTS
                .get(idx)
                .copied()
                .ok_or("missing demo host scenario")?
        } else {
            (SimScenario::from(cli.demo_scenario), 7)
        };
        let mut sim = SimCollector::with_scenario(seed, scenario);
        let preseed = sim.preseed_history(120);
        let label = HostId::new(scenario.host_name())?;
        let mut state = GuiState::with_peers(
            vec![(label, PeerStatus::Local)],
            0,
            cli.theme,
            cli.density,
            custom_tokens,
        );
        for snap in preseed {
            state.push_local_snapshot(snap);
        }
        state.hud_corner = cli.hud_corner;
        state.set_tray_readout(cli.tray_readout);
        state.set_report_source_kind(ReplaySourceKind::DemoSimulation);
        if let Some(markers_path) = &cli.markers_file {
            let _ = state.attach_markers_file(markers_path.clone())?;
        }
        return Ok(LaunchPlan {
            state,
            source: LaunchSourcePlan::DemoSingle { sim, tick_ms },
            initial_handoff,
        });
    }

    build_live_launch_plan(cli, registry, custom_tokens, tick_ms, initial_handoff)
}

fn build_live_launch_plan(
    cli: &Cli,
    registry: &HostRegistry,
    custom_tokens: Option<BaroThemeTokens>,
    tick_ms: u64,
    initial_handoff: Option<HandoffRequest>,
) -> Result<LaunchPlan, Box<dyn std::error::Error>> {
    let host_target = if let Some(explicit) = cli.host.clone() {
        Some(explicit)
    } else if let Some(alias) = initial_handoff.as_ref().and_then(|req| req.host.as_deref()) {
        if alias.eq_ignore_ascii_case("local") {
            None
        } else {
            let Some(entry) = registry.get(alias) else {
                return Err(format!(
                    "unknown host `{alias}` (add via `baro hosts add` before opening via `baro://`)"
                )
                .into());
            };
            if registry.is_inactive(entry.label.as_str()) {
                return Err(format!(
                    "host `{}` is inactive (enable it in Manage hosts before opening via `baro://`)",
                    entry.label.as_str()
                )
                .into());
            }
            Some(alias.to_owned())
        }
    } else {
        None
    };
    let session = LiveSessionConfig::new(
        host_target.clone(),
        cli.peers.clone(),
        !cli.no_autostart,
        tick_ms,
    );
    let launch = registry.launch_registry(cli.host.as_deref(), &cli.peers);
    let plan = session.build_initial_plan(&launch)?;
    let mut state = GuiState::with_peers(
        plan.initial_slots.clone(),
        plan.active_idx,
        cli.theme,
        cli.density,
        custom_tokens,
    )
    .with_plan_endpoints(&plan);
    state.hud_corner = cli.hud_corner;
    state.set_tray_readout(cli.tray_readout);
    let source_kind = if cli.no_autostart && host_target.is_none() && cli.peers.is_empty() {
        ReplaySourceKind::LocalCollector
    } else {
        ReplaySourceKind::LiveDaemon
    };
    state.set_report_source_kind(source_kind);
    if let Some(markers_path) = &cli.markers_file {
        let _ = state.attach_markers_file(markers_path.clone())?;
    }
    Ok(LaunchPlan {
        state,
        source: LaunchSourcePlan::Live {
            plan,
            session,
            initial_hosts: registry.clone(),
        },
        initial_handoff,
    })
}

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
fn has_graphical_display(
    wayland_display: Option<&std::ffi::OsStr>,
    x11_display: Option<&std::ffi::OsStr>,
) -> bool {
    wayland_display.is_some_and(|val| !val.is_empty())
        || x11_display.is_some_and(|val| !val.is_empty())
}

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
fn ensure_graphical_display() -> Result<(), Box<dyn std::error::Error>> {
    let env = gpui::GraphicalEnvironment::detect();
    if has_graphical_display(env.wayland_display.as_deref(), env.x11_display.as_deref()) {
        Ok(())
    } else {
        Err(
            "no graphical display found (set WAYLAND_DISPLAY or DISPLAY, or run `baro` for the TUI)"
                .into(),
        )
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
))]
fn create_application() -> gpui::Application {
    let modes = gpui::WindowingModes::WAYLAND | gpui::WindowingModes::X11;
    #[cfg(target_os = "linux")]
    let modes = modes | gpui::WindowingModes::HEADLESS;
    gpui_platform::linux(modes)
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
)))]
fn create_application() -> gpui::Application {
    gpui_platform::application()
}

fn load_registry_for_cli(
    cli: &Cli,
    registry_path: &std::path::Path,
) -> Result<HostRegistry, Box<dyn std::error::Error>> {
    if cli.demo || cli.demo_multi_host || cli.open_report.is_some() {
        return Ok(HostRegistry::default());
    }
    Ok(load_host_registry(registry_path)?)
}

const DEFAULT_MAIN_WINDOW_WIDTH_PX: f32 = 1120.0;
const DEFAULT_MAIN_WINDOW_HEIGHT_PX: f32 = 700.0;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum RuntimeSessionKind {
    #[default]
    Live,
    OfflineReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppExitDirective {
    QuitNormally,
    TerminateNonZeroOnMacos,
}

const fn exit_directive_for_error(has_fatal_error: bool, is_macos: bool) -> AppExitDirective {
    if has_fatal_error && is_macos {
        AppExitDirective::TerminateNonZeroOnMacos
    } else {
        AppExitDirective::QuitNormally
    }
}

fn finish_app_exit(has_fatal_error: bool, cx: &mut gpui::App) {
    let _ = std::io::Write::flush(&mut std::io::stderr());
    if exit_directive_for_error(has_fatal_error, cfg!(target_os = "macos"))
        == AppExitDirective::TerminateNonZeroOnMacos
    {
        #[cfg(target_os = "macos")]
        {
            // REASON(2026-12-28): GPUI 0.3 on macOS exits 0 via NSApplication.terminate: without returning from app.run().
            #[allow(clippy::exit)]
            std::process::exit(1);
        }
    }
    cx.quit();
}

#[derive(Default)]
struct AppRuntime {
    main_window: Option<WindowHandle<BaroGuiView>>,
    view: Option<Entity<BaroGuiView>>,
    tray: Option<NativeTrayHandle>,
    tray_queue: Option<TrayEventQueue>,
    ctl_queue: Option<TrayEventQueue>,
    ctl_obs: Option<Subscription>,
    last_reported_hud: Option<bool>,
    url_queue: Option<HandoffUrlQueue>,
    fatal_error_slot: Option<Arc<Mutex<Option<String>>>>,
    pending_handoff_urls: Vec<String>,
    last_snapshot: Option<TraySnapshot>,
    session_kind: RuntimeSessionKind,
    quitting: bool,
    prefs_flushed_for_quit: bool,
    open_in_flight: bool,
    view_obs: Option<Subscription>,
    #[cfg(target_os = "linux")]
    display: tray_display::TrayDisplay,
}

fn build_app_runtime(
    is_offline_report: bool,
    fatal_error_slot: Arc<Mutex<Option<String>>>,
) -> (Rc<RefCell<AppRuntime>>, Option<HandoffUrlQueue>) {
    if is_offline_report {
        (
            Rc::new(RefCell::new(AppRuntime {
                url_queue: None,
                fatal_error_slot: Some(fatal_error_slot),
                session_kind: RuntimeSessionKind::OfflineReport,
                ..AppRuntime::default()
            })),
            None,
        )
    } else {
        let queue = HandoffUrlQueue::new();
        (
            Rc::new(RefCell::new(AppRuntime {
                url_queue: Some(queue.clone()),
                fatal_error_slot: Some(fatal_error_slot),
                session_kind: RuntimeSessionKind::Live,
                ..AppRuntime::default()
            })),
            Some(queue),
        )
    }
}

fn flush_view_preferences(
    runtime: &Rc<RefCell<AppRuntime>>,
    timeout: std::time::Duration,
    cx: &gpui::App,
) {
    let view_opt = {
        let mut rt = runtime.borrow_mut();
        if rt.prefs_flushed_for_quit {
            return;
        }
        rt.prefs_flushed_for_quit = true;
        rt.view.clone()
    };
    if let Some(view) = view_opt {
        let outcome = view.read_with(cx, |gui, _| gui.flush_preferences_blocking(timeout));
        if let Some(warning) = outcome.warning_message() {
            let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{warning}\n"));
        }
    }
}

fn quit_app_with_flush(
    runtime: &Rc<RefCell<AppRuntime>>,
    reason: ShutdownReason,
    cx: &mut gpui::App,
) {
    runtime.borrow_mut().quitting = true;
    flush_view_preferences(runtime, std::time::Duration::from_millis(1_500), cx);
    let (tray_queue, ctl_queue, url_queue, view_opt, obs, ctl_obs, fatal_error_slot) = {
        let mut rt = runtime.borrow_mut();
        rt.tray = None;
        rt.main_window = None;
        (
            rt.tray_queue.take(),
            rt.ctl_queue.take(),
            rt.url_queue.take(),
            rt.view.take(),
            rt.view_obs.take(),
            rt.ctl_obs.take(),
            rt.fatal_error_slot.clone(),
        )
    };
    drop(obs);
    drop(ctl_obs);
    if let Some(queue) = tray_queue {
        queue.close();
    }
    if let Some(queue) = ctl_queue {
        queue.close();
    }
    if let Some(queue) = url_queue {
        queue.close();
    }
    if let Some(view) = view_opt {
        view.update(cx, |gui, cx| {
            gui.set_keep_alive_in_tray(false);
            gui.close_hud_overlay(cx);
            gui.close_quick_glance(cx);
            let _ = gui.detach_sessions_for_shutdown(reason);
        });
    }
    let has_fatal_error =
        fatal_error_slot.is_some_and(|slot| slot.lock().is_ok_and(|guard| guard.is_some()));
    finish_app_exit(has_fatal_error, cx);
}

fn startup_overlay_flags_with(cli: &Cli, tray_helper_running: bool) -> (bool, bool) {
    let is_offline = cli.open_report.is_some();
    (
        cli.hud && !is_offline && !cli.debug_state,
        cli.no_tray
            || cli.tray_control_stdin
            || is_offline
            || cli.debug_state
            || tray_helper_running,
    )
}

fn spawn_tray_control_reader(queue: TrayEventQueue) {
    let _ = std::thread::Builder::new()
        .name(String::from("baro-tray-ctl"))
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            while let Ok(Some(maybe_line)) = baro_tray::control::read_bounded_line(&mut reader) {
                let Some(line) = maybe_line else {
                    continue;
                };
                if let Ok(cmd) = baro_tray::control::decode_control_command(&line)
                    && let Some(event) = cmd.into_tray_event()
                {
                    queue.push(event);
                }
            }
            queue.close();
        });
}

fn emit_tray_control_hud_status(runtime: &Rc<RefCell<AppRuntime>>, active: bool) {
    {
        let mut rt = runtime.borrow_mut();
        if rt.ctl_queue.is_none() || rt.last_reported_hud == Some(active) {
            return;
        }
        rt.last_reported_hud = Some(active);
    }
    let status = baro_tray::control::TrayControlStatus::HudActive { active };
    if let Ok(line) = baro_tray::control::encode_control_status(&status) {
        let mut stdout = std::io::stdout().lock();
        let _ = std::io::Write::write_all(&mut stdout, line.as_bytes());
        let _ = std::io::Write::flush(&mut stdout);
    }
}

fn install_control_and_url_listeners(
    runtime: &Rc<RefCell<AppRuntime>>,
    url_queue: Option<HandoffUrlQueue>,
    ctl_queue: Option<TrayEventQueue>,
    cx: &mut gpui::App,
) {
    if let Some(url_rx) = url_queue {
        let rt_urls = Rc::clone(runtime);
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            while let Some(raw_url) = url_rx.recv().await {
                let keep = cx.update(|cx| {
                    dispatch_handoff_url(&rt_urls, &raw_url, cx);
                    !rt_urls.borrow().quitting
                });
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }
    if let Some(ctl_rx) = ctl_queue {
        let rt_ctl = Rc::clone(runtime);
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            while let Some(ev) = ctl_rx.recv().await {
                let keep = cx.update(|cx| {
                    dispatch_tray_event(&rt_ctl, ev, cx);
                    !rt_ctl.borrow().quitting
                });
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }
}

fn install_tray_control_observer(
    runtime: &Rc<RefCell<AppRuntime>>,
    view: &Entity<BaroGuiView>,
    cx: &mut gpui::App,
) {
    if runtime.borrow().ctl_queue.is_none() {
        return;
    }
    let initial_hud = view.read_with(cx, |gui, _| gui.is_hud_active());
    emit_tray_control_hud_status(runtime, initial_hud);
    let rt_obs = Rc::clone(runtime);
    let ctl_obs = cx.observe(view, move |view, cx| {
        let active = view.read_with(cx, |gui, _| gui.is_hud_active());
        emit_tray_control_hud_status(&rt_obs, active);
    });
    runtime.borrow_mut().ctl_obs = Some(ctl_obs);
}

#[cfg(test)]
fn startup_overlay_flags(cli: &Cli) -> (bool, bool) {
    startup_overlay_flags_with(cli, false)
}

fn debug_state_config_for_cli(
    cli: &Cli,
    exit_error_slot: Option<Arc<Mutex<Option<String>>>>,
) -> Option<GuiDebugStateConfig> {
    if cli.debug_state || cli.debug_state_out.is_some() {
        Some(GuiDebugStateConfig {
            one_shot: cli.debug_state,
            out_path: cli.debug_state_out.clone(),
            exit_error_slot,
        })
    } else {
        None
    }
}

fn dispatch_handoff_url(runtime: &Rc<RefCell<AppRuntime>>, raw_url: &str, cx: &mut gpui::App) {
    let view_opt = {
        let mut rt = runtime.borrow_mut();
        if rt.quitting || rt.session_kind == RuntimeSessionKind::OfflineReport {
            return;
        }
        if rt.view.is_none() {
            if rt.pending_handoff_urls.len() < 8 {
                rt.pending_handoff_urls.push(raw_url.to_owned());
            }
            return;
        }
        rt.view.clone()
    };
    let Some(view) = view_opt else {
        return;
    };
    if view.read_with(cx, |gui, _| gui.is_offline_report_mode()) {
        return;
    }
    match parse_handoff_uri(raw_url) {
        Ok(request) => {
            view.update(cx, |gui, cx| {
                let _ = gui.apply_handoff_request(&request, cx);
            });
            open_or_focus_main_window(runtime, cx);
        }
        Err(_) => {
            view.update(cx, |gui, cx| {
                gui.state.handoff_notice = Some(String::from("Ignored invalid handoff link"));
                cx.notify();
            });
        }
    }
}

fn build_app_menus(is_offline_report: bool) -> Vec<Menu> {
    let about = MenuItem::action("About Baro", baro_gui::actions::AboutBaro);
    let close = MenuItem::action("Close window", CloseWindow);
    let quit = MenuItem::action("Quit Baro", QuitApp);
    let appearance = MenuItem::action("Appearance and motion…", OpenPreferences);

    if is_offline_report {
        let mut menus = Vec::new();
        if cfg!(target_os = "macos") {
            menus.push(Menu::new("Baro").items([
                about,
                MenuItem::separator(),
                appearance,
                MenuItem::separator(),
                quit,
            ]));
            menus.push(Menu::new("File").items([close]));
        } else {
            menus.push(Menu::new("File").items([close, quit]));
            menus.push(Menu::new("Settings").items([appearance]));
            menus.push(Menu::new("Help").items([about]));
        }
        return menus;
    }

    let settings = || {
        [
            MenuItem::action(
                "Manage lenses and hosts…",
                baro_gui::actions::ManagePreferences,
            ),
            MenuItem::action("Daemon settings…", baro_gui::actions::DaemonSettings),
            MenuItem::action("Appearance and motion…", OpenPreferences),
        ]
    };
    let mut help = Menu::new("Help").items([MenuItem::action(
        "Getting started",
        baro_gui::actions::GettingStarted,
    )]);
    let mut menus = Vec::new();
    if cfg!(target_os = "macos") {
        let mut app = Menu::new("Baro").items([about, MenuItem::separator()]);
        app.items.extend(settings());
        app.items.extend([MenuItem::separator(), quit]);
        menus.push(app);
        menus.push(Menu::new("File").items([close]));
    } else {
        menus.push(Menu::new("File").items([close, quit]));
        menus.push(Menu::new("Settings").items(settings()));
        help.items.push(about);
    }
    menus.push(Menu::new("View").items([
        MenuItem::action("Toggle Quick-Glance", ToggleQuickGlance),
        MenuItem::action("Toggle gaming HUD", ToggleHudOverlay),
        MenuItem::action("Move gaming HUD", CycleHudCorner),
        MenuItem::action("Change tray readout", CycleTrayReadout),
    ]));
    menus.push(help);
    menus
}

fn configure_global_actions_and_menus(
    runtime: &Rc<RefCell<AppRuntime>>,
    is_offline_report: bool,
    cx: &mut gpui::App,
) {
    let rt_quit = Rc::clone(runtime);
    cx.on_action::<QuitApp>(move |_, cx| {
        quit_app_with_flush(&rt_quit, ShutdownReason::ExplicitQuit, cx);
    });
    cx.on_action::<CloseWindow>(|_, cx| {
        cx.defer(|cx| {
            if let Some(active) = cx.active_window() {
                let _ = active.update(cx, |_, window, _| window.remove_window());
            }
        });
    });
    if !is_offline_report {
        let rt_qg = Rc::clone(runtime);
        cx.on_action::<ToggleQuickGlance>(move |_, cx| {
            dispatch_tray_event(&rt_qg, TrayEvent::ToggleQuickGlance(None), cx);
        });
        let rt_hud = Rc::clone(runtime);
        cx.on_action::<ToggleHudOverlay>(move |_, cx| {
            dispatch_tray_event(
                &rt_hud,
                TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay),
                cx,
            );
        });
        let rt_corner = Rc::clone(runtime);
        cx.on_action::<CycleHudCorner>(move |_, cx| {
            let (quitting, main_win, view_opt) = {
                let rt = rt_corner.borrow();
                (rt.quitting, rt.main_window, rt.view.clone())
            };
            if quitting {
                return;
            }
            if let Some(win) = main_win {
                let _ = win.update(cx, |gui, window, cx| {
                    gui.cycle_hud_corner_from_app(Some(window), cx);
                });
            } else if let Some(view) = view_opt {
                view.update(cx, |gui, cx| gui.cycle_hud_corner_from_app(None, cx));
            }
        });
        let rt_readout = Rc::clone(runtime);
        cx.on_action::<CycleTrayReadout>(move |_, cx| {
            let (quitting, view_opt) = {
                let rt = rt_readout.borrow();
                (rt.quitting, rt.view.clone())
            };
            if !quitting && let Some(view) = view_opt {
                view.update(cx, |gui, cx| {
                    if !gui.is_offline_report_mode() {
                        gui.state.apply_action(GuiAction::CycleTrayReadout);
                        cx.notify();
                    }
                });
            }
        });
    }
    let mut keys = vec![
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("ctrl-q", QuitApp, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("ctrl-w", CloseWindow, None),
    ];
    if !is_offline_report {
        // Display-only context so macOS NSMenu shows shortcuts while `BaroGuiView::handle_key_down`
        // stays the single repeat-guarded, propagation-stopping handler across all platforms.
        keys.push(KeyBinding::new(
            "cmd-shift-o",
            ToggleHudOverlay,
            Some("MenuShortcutHint"),
        ));
        keys.push(KeyBinding::new(
            "cmd-shift-g",
            ToggleQuickGlance,
            Some("MenuShortcutHint"),
        ));
    }
    cx.bind_keys(keys);
    cx.set_menus(build_app_menus(is_offline_report));
}

fn open_or_focus_main_window(runtime: &Rc<RefCell<AppRuntime>>, cx: &mut gpui::App) {
    let (quitting, main_win, existing_view, in_flight) = {
        let rt = runtime.borrow();
        (
            rt.quitting,
            rt.main_window,
            rt.view.clone(),
            rt.open_in_flight,
        )
    };
    if quitting {
        return;
    }
    if let Some(win) = main_win {
        if win
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            cx.activate(true);
            return;
        }
        runtime.borrow_mut().main_window = None;
    }
    if in_flight {
        return;
    }
    let Some(view) = existing_view else {
        return;
    };
    runtime.borrow_mut().open_in_flight = true;
    let (target_os, init_bg) = view.read_with(cx, |gui, _| {
        (
            gui.state.target_os(),
            gui.state.platform_chrome().window_background,
        )
    });
    let bounds = Bounds::centered(
        None,
        size(
            px(DEFAULT_MAIN_WINDOW_WIDTH_PX),
            px(DEFAULT_MAIN_WINDOW_HEIGHT_PX),
        ),
        cx,
    );
    let view_for_open = view.clone();
    let open_task = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_background: init_bg,
            titlebar: Some(main_window_titlebar_options(target_os)),
            show: !cfg!(target_os = "macos"),
            focus: !cfg!(target_os = "macos"),
            ..Default::default()
        },
        move |window, cx| {
            view_for_open.update(cx, |gui, cx| gui.attach_main_window(window, cx));
            view_for_open
        },
    );
    let rt_done = Rc::clone(runtime);
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        let res = open_task.await;
        cx.update(|cx| {
            let mut rt = rt_done.borrow_mut();
            rt.open_in_flight = false;
            if !rt.quitting
                && let Ok(win) = res
                && win.entity(cx).is_ok()
            {
                rt.main_window = Some(win);
                drop(rt);
                cx.activate(true);
            }
        });
    })
    .detach();
}

fn sync_tray_from_view(
    runtime: &Rc<RefCell<AppRuntime>>,
    view: &Entity<BaroGuiView>,
    cx: &mut gpui::App,
) {
    let next = view.read_with(cx, |gui, _| {
        build_tray_snapshot(&gui.state, gui.is_hud_active())
    });
    let mut rt = runtime.borrow_mut();
    if rt.last_snapshot.as_ref() == Some(&next) {
        return;
    }
    if let Some(tray) = &rt.tray {
        tray.update(next.clone());
    }
    rt.last_snapshot = Some(next);
}

fn update_window_or_view(
    runtime: &Rc<RefCell<AppRuntime>>,
    main_win: Option<gpui::WindowHandle<BaroGuiView>>,
    view_opt: Option<&Entity<BaroGuiView>>,
    cx: &mut gpui::App,
    f: impl FnOnce(&mut BaroGuiView, Option<&gpui::Window>, &mut gpui::Context<BaroGuiView>),
) {
    let mut f_opt = Some(f);
    if let Some(win) = main_win {
        if win
            .update(cx, |gui, window, cx| {
                if let Some(cb) = f_opt.take() {
                    cb(gui, Some(window), cx);
                }
            })
            .is_ok()
        {
            return;
        }
        runtime.borrow_mut().main_window = None;
    }
    if let Some(cb) = f_opt.take()
        && let Some(view) = view_opt
    {
        view.update(cx, |gui, cx| cb(gui, None, cx));
    }
}

fn dispatch_tray_event(runtime: &Rc<RefCell<AppRuntime>>, event: TrayEvent, cx: &mut gpui::App) {
    let (quitting, main_win, view_opt) = {
        let rt = runtime.borrow();
        (rt.quitting, rt.main_window, rt.view.clone())
    };
    if quitting {
        return;
    }
    let is_offline = view_opt
        .as_ref()
        .is_some_and(|view| view.read_with(cx, |gui, _| gui.is_offline_report_mode()));
    if is_offline
        && !matches!(
            event,
            TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow | TrayMenuCommand::Quit)
        )
    {
        return;
    }

    match event {
        TrayEvent::ToggleQuickGlance(anchor) => {
            update_window_or_view(runtime, main_win, view_opt.as_ref(), cx, |gui, win, cx| {
                gui.toggle_quick_glance_from_tray(anchor, win, cx);
            });
        }
        TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow) => {
            open_or_focus_main_window(runtime, cx);
        }
        TrayEvent::MenuAction(TrayMenuCommand::ToggleQuickGlance) => {
            update_window_or_view(runtime, main_win, view_opt.as_ref(), cx, |gui, win, cx| {
                gui.toggle_quick_glance(win, cx);
            });
        }
        TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay) => {
            update_window_or_view(runtime, main_win, view_opt.as_ref(), cx, |gui, win, cx| {
                if let Some(window) = win {
                    gui.toggle_hud_overlay(window, cx);
                } else {
                    gui.toggle_hud_overlay_from_tray(cx);
                }
            });
        }
        TrayEvent::SelectHost(origin) => {
            if let Some(view) = view_opt {
                view.update(cx, |gui, cx| {
                    let _ = gui.select_host_by_origin_flushing_deferred(&origin);
                    cx.notify();
                });
            }
        }
        TrayEvent::MenuAction(TrayMenuCommand::SelectHost(idx)) => {
            let target_origin = runtime
                .borrow()
                .last_snapshot
                .as_ref()
                .and_then(|snap| snap.peers.get(idx))
                .map(|peer| peer.origin.clone());
            if let (Some(view), Some(origin)) = (view_opt, target_origin) {
                view.update(cx, |gui, cx| {
                    let _ = gui.select_host_by_origin_flushing_deferred(&origin);
                    cx.notify();
                });
            }
        }
        TrayEvent::MenuAction(TrayMenuCommand::SetReadoutMode(mode)) => {
            if let Some(view) = view_opt {
                view.update(cx, |gui, cx| {
                    gui.state.set_tray_readout(mode);
                    cx.notify();
                });
            }
        }
        TrayEvent::MenuAction(TrayMenuCommand::Quit) => {
            quit_app_with_flush(runtime, ShutdownReason::ExplicitQuit, cx);
        }
    }
}

fn install_tray_and_callbacks(
    runtime: &Rc<RefCell<AppRuntime>>,
    view: &Entity<BaroGuiView>,
    no_tray: bool,
    cx: &mut gpui::App,
) {
    let rt_open = Rc::clone(runtime);
    let open_cb = Rc::new(move |cx: &mut gpui::App| {
        open_or_focus_main_window(&rt_open, cx);
    });
    let rt_quit = Rc::clone(runtime);
    let quit_cb = Rc::new(move |cx: &mut gpui::App| {
        quit_app_with_flush(&rt_quit, ShutdownReason::ExplicitQuit, cx);
    });
    view.update(cx, |gui, _| {
        gui.set_app_callbacks(open_cb, quit_cb);
    });

    if no_tray {
        return;
    }

    let initial = view.read_with(cx, |gui, _| {
        build_tray_snapshot(&gui.state, gui.is_hud_active())
    });
    let queue = TrayEventQueue::new();
    let register = {
        let snapshot = initial.clone();
        let events = queue.clone();
        move || NativeTrayHandle::start(snapshot, events)
    };
    #[cfg(target_os = "linux")]
    {
        let pending = cx.background_spawn(async move { register() });
        let runtime = Rc::clone(runtime);
        let view = view.clone();
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            if let Some(tray) = pending.await {
                cx.update(|cx| {
                    if runtime.borrow().quitting || cx.windows().is_empty() {
                        return;
                    }
                    attach_tray(&runtime, &view, tray, queue, initial, cx);
                    sync_tray_from_view(&runtime, &view, cx);
                });
            }
        })
        .detach();
    }
    #[cfg(not(target_os = "linux"))]
    if let Some(tray) = register() {
        attach_tray(runtime, view, tray, queue, initial, cx);
    }
}

fn attach_tray(
    runtime: &Rc<RefCell<AppRuntime>>,
    view: &Entity<BaroGuiView>,
    tray: NativeTrayHandle,
    queue: TrayEventQueue,
    initial: TraySnapshot,
    cx: &mut gpui::App,
) {
    // GPUI defaults to QuitMode::LastWindowClosed off macOS, which exits after on_window_closed.
    cx.set_quit_mode(gpui::QuitMode::Explicit);
    view.update(cx, |gui, _| gui.set_keep_alive_in_tray(true));
    let rt_obs = Rc::clone(runtime);
    let view_obs = cx.observe(view, move |view, cx| {
        sync_tray_from_view(&rt_obs, &view, cx);
    });

    {
        let mut rt = runtime.borrow_mut();
        rt.tray = Some(tray);
        rt.tray_queue = Some(queue.clone());
        rt.last_snapshot = Some(initial);
        rt.view_obs = Some(view_obs);
    }

    let rt_events = Rc::clone(runtime);
    let queue_rx = queue;
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        while let Some(ev) = queue_rx.recv().await {
            #[cfg(target_os = "linux")]
            if !tray_display::prepare(&rt_events, &ev, cx).await {
                continue;
            }
            let keep = cx.update(|cx| {
                dispatch_tray_event(&rt_events, ev, cx);
                !rt_events.borrow().quitting
            });
            if !keep {
                break;
            }
        }
    })
    .detach();
}

fn install_app_lifecycle_hooks(runtime: &Rc<RefCell<AppRuntime>>, cx: &mut gpui::App) {
    let rt_exit = Rc::clone(runtime);
    cx.on_app_quit(move |cx| {
        let (queue, ctl_queue, url_queue, view_opt, obs, ctl_obs, already_flushed) = {
            let mut rt = rt_exit.borrow_mut();
            let already = rt.prefs_flushed_for_quit;
            rt.quitting = true;
            rt.prefs_flushed_for_quit = true;
            rt.tray = None;
            rt.main_window = None;
            (
                rt.tray_queue.take(),
                rt.ctl_queue.take(),
                rt.url_queue.take(),
                rt.view.take(),
                rt.view_obs.take(),
                rt.ctl_obs.take(),
                already,
            )
        };
        drop(obs);
        drop(ctl_obs);
        if let Some(q) = queue {
            q.close();
        }
        if let Some(q) = ctl_queue {
            q.close();
        }
        if let Some(q) = url_queue {
            q.close();
        }
        if let Some(view) = view_opt {
            let outcome = view.update(cx, |gui, cx| {
                gui.set_keep_alive_in_tray(false);
                gui.close_hud_overlay(cx);
                gui.close_quick_glance(cx);
                let flush = if already_flushed {
                    baro_gui::view::GuiPrefsFlushOutcome::Clean
                } else {
                    // Bounded within GPUI 0.3.0's 200ms on_app_quit budget for OS-initiated quits.
                    gui.flush_preferences_blocking(std::time::Duration::from_millis(150))
                };
                let _ = gui.detach_sessions_for_shutdown(ShutdownReason::AppQuit);
                flush
            });
            if let Some(warning) = outcome.warning_message() {
                let _ =
                    std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{warning}\n"));
            }
        }
        async {}
    })
    .detach();

    let rt_closed = Rc::clone(runtime);
    cx.on_window_closed(move |cx, closed_id| {
        let keep_alive = {
            let mut rt = rt_closed.borrow_mut();
            if rt
                .main_window
                .is_some_and(|win| win.window_id() == closed_id)
            {
                rt.main_window = None;
            }
            rt.tray.is_some() && !rt.quitting
        };
        if !cx.windows().is_empty() {
            return;
        }
        if keep_alive {
            #[cfg(target_os = "linux")]
            tray_display::schedule_release(&rt_closed, cx);
        } else {
            quit_app_with_flush(&rt_closed, ShutdownReason::WindowClose, cx);
        }
    })
    .detach();
}

// REASON(2026-12-28): Initial window startup wires launch plan, preferences, overlay flags, debug config, and startup error channel.
#[allow(clippy::too_many_arguments)]
fn open_initial_main_window(
    runtime: &Rc<RefCell<AppRuntime>>,
    plan: LaunchPlan,
    prefs: ClientPreferencesInit,
    open_hud: bool,
    no_tray: bool,
    debug_state_cfg: Option<GuiDebugStateConfig>,
    startup_err_handle: &Arc<Mutex<Option<String>>>,
    cx: &mut gpui::App,
) {
    let target_os = plan.state.target_os();
    let init_bg = plan.state.platform_chrome().window_background;
    let initial_handoff = plan.initial_handoff.clone();
    let bounds = Bounds::centered(
        None,
        size(
            px(DEFAULT_MAIN_WINDOW_WIDTH_PX),
            px(DEFAULT_MAIN_WINDOW_HEIGHT_PX),
        ),
        cx,
    );
    let rt_open = Rc::clone(runtime);
    let rt_view = Rc::clone(runtime);
    let open_task = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_background: init_bg,
            titlebar: Some(main_window_titlebar_options(target_os)),
            show: !cfg!(target_os = "macos"),
            focus: !cfg!(target_os = "macos"),
            ..Default::default()
        },
        move |window, cx| {
            let (init_state, init_source, live_meta) = plan.into_state_and_source();
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            window.on_next_frame(|_, cx| {
                cx.background_spawn(async { baro_gui::release_startup_memory() })
                    .detach();
            });
            let rt_cb_open = Rc::clone(&rt_view);
            let rt_cb_quit = Rc::clone(&rt_view);
            let view = cx.new(|cx| {
                let mut gui = BaroGuiView::new(init_state, init_source, window, cx);
                if let Some((session, initial_hosts)) = live_meta {
                    gui.set_live_session(session, initial_hosts);
                }
                gui.set_client_preferences(prefs);
                gui.set_app_callbacks(
                    Rc::new(move |cx: &mut gpui::App| open_or_focus_main_window(&rt_cb_open, cx)),
                    Rc::new(move |cx: &mut gpui::App| {
                        quit_app_with_flush(&rt_cb_quit, ShutdownReason::ExplicitQuit, cx);
                    }),
                );
                if let Some(req) = initial_handoff {
                    gui.apply_initial_handoff(req);
                }
                if let Some(cfg) = debug_state_cfg {
                    gui.configure_debug_state(cfg);
                }
                gui
            });
            if open_hud {
                view.update(cx, |gui, cx| gui.open_hud_overlay(window, cx));
            }
            if !rt_view.borrow().quitting {
                rt_view.borrow_mut().view = Some(view.clone());
            }
            view
        },
    );

    let err_slot = Arc::clone(startup_err_handle);
    cx.spawn(async move |cx: &mut gpui::AsyncApp| match open_task.await {
        Ok(main_win) => {
            cx.update(|cx| {
                let Ok(view) = main_win.entity(cx) else {
                    return;
                };
                let pending_urls = {
                    let mut rt = rt_open.borrow_mut();
                    if rt.quitting {
                        return;
                    }
                    rt.main_window = Some(main_win);
                    rt.view = Some(view.clone());
                    std::mem::take(&mut rt.pending_handoff_urls)
                };
                install_tray_and_callbacks(&rt_open, &view, no_tray, cx);
                install_tray_control_observer(&rt_open, &view, cx);
                for url in pending_urls {
                    dispatch_handoff_url(&rt_open, &url, cx);
                }
            });
        }
        Err(err) => {
            let msg = err.to_string();
            if let Ok(mut guard) = err_slot.lock()
                && guard.is_none()
            {
                *guard = Some(msg.clone());
            }
            let mut stderr = std::io::stderr();
            let _ = std::io::Write::write_fmt(&mut stderr, format_args!("baro-gui: {msg}\n"));
            let _ = std::io::Write::flush(&mut stderr);
            cx.update(|cx| quit_app_with_flush(&rt_open, ShutdownReason::AppQuit, cx));
        }
    })
    .detach();
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let result = run();
    #[cfg(windows)]
    if let Err(error) = &result {
        baro_gui::show_startup_error(&error.to_string());
    }
    result
}

fn build_startup_preferences(matches: &clap::ArgMatches, cli: &Cli) -> ClientPreferencesInit {
    let prefs_target = barod::preferences::default_client_preferences_target();
    let (saved_client, load_error) =
        match barod::preferences::load_client_preferences_for(&prefs_target) {
            Ok(loaded) => (Some(loaded), None),
            Err(err) => (None, Some(err.to_string())),
        };
    let mut active_prefs = Personalization::from(saved_client.unwrap_or_default());
    let cli_theme_override =
        matches.value_source("theme") == Some(clap::parser::ValueSource::CommandLine);
    let cli_density_override =
        matches.value_source("density") == Some(clap::parser::ValueSource::CommandLine);
    let mut cli_overrides = if cli_theme_override {
        active_prefs.choose_theme(cli.theme);
        CliPreferenceOverrides::for_theme(cli.theme)
    } else {
        CliPreferenceOverrides::default()
    };
    if cli_density_override {
        active_prefs.density = cli.density;
        cli_overrides = cli_overrides.with_density(true);
    }
    ClientPreferencesInit {
        active: active_prefs,
        saved: saved_client,
        target: Some(prefs_target),
        load_error,
        cli_overrides,
        reduce_motion: system_reduce_motion(),
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let matches = Cli::command().try_get_matches().unwrap_or_else(|error| {
        #[cfg(windows)]
        if error.use_stderr() {
            baro_gui::show_startup_error(&error.to_string());
        }
        error.exit()
    });
    let cli = Cli::from_arg_matches(&matches)?;
    if cli.ensure_daemon {
        barod::client::ensure_local_daemon(&barod::server::default_socket_path(), true)?;
        return Ok(());
    }
    let startup_prefs = build_startup_preferences(&matches, &cli);
    let custom_tokens = load_custom_tokens(&cli)?;
    let is_offline_report = cli.open_report.is_some();
    let registry = load_registry_for_cli(&cli, &default_hosts_registry_path())?;
    let mut launch_plan = build_launch_plan(&cli, &registry, custom_tokens)?;
    if !is_offline_report {
        launch_plan.state = launch_plan
            .state
            .with_host_registry(registry)
            .with_lenses(load_lenses()?);
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    ))]
    ensure_graphical_display()?;
    let (open_hud, no_tray) = startup_overlay_flags_with(&cli, baro_tray::is_tray_helper_running());
    let mut plan_opt = Some(launch_plan);
    let startup_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let startup_err_handle = Arc::clone(&startup_error);
    let debug_state_cfg = debug_state_config_for_cli(&cli, Some(Arc::clone(&startup_error)));

    baro_gui::init_overlay_platform_env();
    let (runtime, url_queue) = build_app_runtime(is_offline_report, Arc::clone(&startup_error));
    let ctl_queue = (cli.tray_control_stdin && !is_offline_report).then(|| {
        let q = TrayEventQueue::new();
        runtime.borrow_mut().ctl_queue = Some(q.clone());
        spawn_tray_control_reader(q.clone());
        q
    });
    let rt_reopen = Rc::clone(&runtime);
    let app = create_application();
    app.text_system().add_fonts(vec![
        Cow::Borrowed(include_bytes!("../fonts/PaperMono/PaperMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../fonts/PaperMono/PaperMono-Medium.ttf")),
    ])?;
    if let Some(url_tx) = url_queue.clone() {
        app.on_open_urls(move |urls| {
            url_tx.push_all(urls);
        });
    }
    app.on_reopen(move |cx| {
        #[cfg(target_os = "linux")]
        if let Some(queue) = &rt_reopen.borrow().tray_queue {
            queue.push(TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow));
            return;
        }
        open_or_focus_main_window(&rt_reopen, cx);
    });
    app.run(move |cx| {
        cx.on_text_scale_factor_change(gpui::App::refresh_windows)
            .detach();
        configure_global_actions_and_menus(&runtime, is_offline_report, cx);
        install_app_lifecycle_hooks(&runtime, cx);
        install_control_and_url_listeners(&runtime, url_queue, ctl_queue, cx);
        if let Some(plan) = plan_opt.take() {
            open_initial_main_window(
                &runtime,
                plan,
                startup_prefs,
                open_hud,
                no_tray,
                debug_state_cfg,
                &startup_err_handle,
                cx,
            );
        }
        cx.activate(true);
    });

    if let Ok(mut guard) = startup_error.lock()
        && let Some(err) = guard.take()
    {
        return Err(err.into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};

    use super::*;

    #[test]
    fn offline_report_disables_startup_hud_tray_and_live_menus() {
        let offline_cli =
            Cli::try_parse_from(["baro-gui", "--open-report", "/tmp/report.json", "--hud"])
                .expect("offline cli");
        assert_eq!(startup_overlay_flags(&offline_cli), (false, true));

        let menus = build_app_menus(true);
        assert!(
            !menus.iter().any(|menu| menu.name == "View"),
            "offline menus must omit View (HUD/Quick-Glance/Tray)"
        );
        let all_labels: Vec<String> = menus
            .iter()
            .flat_map(|menu| {
                menu.items.iter().filter_map(|item| match item {
                    MenuItem::Action { name, .. } => Some(name.to_string()),
                    _ => None,
                })
            })
            .collect();
        for forbidden in [
            "Manage lenses and hosts…",
            "Daemon settings…",
            "Getting started",
            "Toggle Quick-Glance",
            "Toggle gaming HUD",
        ] {
            assert!(
                !all_labels.iter().any(|label| label == forbidden),
                "offline menus must omit live item {forbidden:?}; got {all_labels:?}"
            );
        }
        for required in [
            "Appearance and motion…",
            "About Baro",
            "Close window",
            "Quit Baro",
        ] {
            assert!(
                all_labels.iter().any(|label| label == required),
                "offline menus must retain {required:?}; got {all_labels:?}"
            );
        }
    }

    #[test]
    fn launch_plan_honors_host_flag_in_demo_and_no_autostart_keeps_registry_peers() {
        let mut registry = HostRegistry::default();
        registry.upsert(HostEntry {
            label: HostId::new("linux-ml").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("linux-ml"),
                port: 47621,
            }],
            icon: None,
        });

        let demo_cli = Cli::try_parse_from(["baro-gui", "--demo-multi-host", "--host", "linux-ml"])
            .expect("demo cli");
        let demo_plan = build_launch_plan(&demo_cli, &registry, None).expect("demo plan");
        assert_eq!(demo_plan.state.active_host_index(), 1);
        assert_eq!(demo_plan.state.active_view().host_label, "linux-ml");

        let no_auto_cli = Cli::try_parse_from(["baro-gui", "--no-autostart"]).expect("no-auto");
        let live_plan = build_launch_plan(&no_auto_cli, &registry, None).expect("live plan");
        assert_eq!(live_plan.state.host_count(), 2);
        assert!(matches!(
            &live_plan.source,
            LaunchSourcePlan::Live { plan, .. }
                if plan.specs.len() == 2
                    && matches!(
                        plan.specs.first(),
                        Some(barod::client::PeerSpec::LocalDaemonOrFallback {
                            autostart: false,
                            ..
                        })
                    )
        ));
    }

    #[test]
    fn launch_plan_for_builtin_local_never_dials_an_inactive_host_named_local() {
        let mut registry = HostRegistry::default();
        registry.upsert(HostEntry {
            label: HostId::new("local").expect("id"),
            endpoints: vec![Endpoint::parse("tcp://10.0.0.66:47621").expect("tcp")],
            icon: None,
        });
        let remote_count = |registry: &HostRegistry| {
            let cli = Cli::try_parse_from(["baro-gui", "-S", "local"]).expect("cli");
            let launch = build_launch_plan(&cli, registry, None).expect("plan");
            assert_eq!(launch.state.active_host_index(), 0);
            let LaunchSourcePlan::Live { plan, .. } = &launch.source else {
                return None;
            };
            Some(
                plan.specs
                    .iter()
                    .filter(|spec| matches!(spec, barod::client::PeerSpec::Remote { .. }))
                    .count(),
            )
        };
        assert_eq!(remote_count(&registry), Some(1), "active hosts still load");
        registry.mark_inactive("local");
        assert_eq!(remote_count(&registry), Some(0));
    }

    #[test]
    fn launch_plan_rejects_local_alias_and_disambiguates_colliding_peer_uris() {
        let registry = HostRegistry::default();
        let bad_local =
            Cli::try_parse_from(["baro-gui", "--peer", "local=tcp://10.0.0.1:47621"]).expect("cli");
        assert!(build_launch_plan(&bad_local, &registry, None).is_err());

        let colliding = Cli::try_parse_from([
            "baro-gui",
            "--peer",
            "tcp://10.0.0.5:47621",
            "--peer",
            "tcp://10.0.0.5:47622",
        ])
        .expect("cli");
        let plan = build_launch_plan(&colliding, &registry, None).expect("colliding plan");
        let summaries = plan.state.peer_summaries();
        let names: Vec<&str> = summaries.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(names, vec!["local", "10.0.0.5", "10.0.0.5-2"]);
    }

    #[test]
    fn demo_modes_ignore_malformed_hosts_registry_while_live_mode_rejects_it() {
        let nonce = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .map_or(0, |d| d.as_nanos());
        let bad_path = std::env::temp_dir().join(format!("baro-gui-malformed-hosts-{nonce}.json"));
        std::fs::write(&bad_path, "{ not valid json").expect("write malformed hosts");

        let demo_cli = Cli::try_parse_from(["baro-gui", "--demo"]).expect("demo cli");
        assert!(load_registry_for_cli(&demo_cli, &bad_path).is_ok());

        let demo_multi_cli =
            Cli::try_parse_from(["baro-gui", "--demo-multi-host"]).expect("demo-multi cli");
        assert!(load_registry_for_cli(&demo_multi_cli, &bad_path).is_ok());

        let live_cli = Cli::try_parse_from(["baro-gui"]).expect("live cli");
        assert!(load_registry_for_cli(&live_cli, &bad_path).is_err());

        let _ = std::fs::remove_file(&bad_path);
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    ))]
    #[test]
    fn graphical_display_check_rejects_missing_or_empty_display_vars() {
        use std::ffi::OsStr;

        assert!(!has_graphical_display(None, None));
        assert!(!has_graphical_display(
            Some(OsStr::new("")),
            Some(OsStr::new(""))
        ));
        assert!(has_graphical_display(Some(OsStr::new("wayland-1")), None));
        assert!(has_graphical_display(None, Some(OsStr::new(":0"))));
    }

    #[test]
    fn hud_cli_flags_populate_launch_plan_corner() {
        let registry = HostRegistry::default();
        let cli = Cli::try_parse_from([
            "baro-gui",
            "--demo-multi-host",
            "--hud",
            "--hud-corner",
            "bottom-left",
        ])
        .expect("hud cli");
        assert!(cli.hud);
        let plan = build_launch_plan(&cli, &registry, None).expect("hud plan");
        assert_eq!(plan.state.hud_corner, HudCorner::BottomLeft);
    }

    #[test]
    fn default_cli_theme_is_native_and_flags_override() {
        let default_cli = Cli::try_parse_from(["baro-gui", "--demo"]).expect("default cli");
        assert_eq!(default_cli.theme, GuiThemeMode::Native);

        let dark_cli =
            Cli::try_parse_from(["baro-gui", "--demo", "--theme", "dark"]).expect("dark cli");
        assert_eq!(dark_cli.theme, GuiThemeMode::Dark);

        let daylight_cli = Cli::try_parse_from(["baro-gui", "--demo", "--theme", "daylight"])
            .expect("daylight cli");
        assert_eq!(daylight_cli.theme, GuiThemeMode::Daylight);
    }

    #[test]
    fn tray_cli_flags_default_enabled_and_populate_readout_mode() {
        let registry = HostRegistry::default();
        let default_cli = Cli::try_parse_from(["baro-gui", "--demo"]).expect("default cli");
        assert!(!default_cli.no_tray);
        assert_eq!(default_cli.tray_readout, TrayReadoutMode::Off);
        let default_plan = build_launch_plan(&default_cli, &registry, None).expect("default plan");
        assert_eq!(default_plan.state.tray_readout, TrayReadoutMode::Off);

        let cpu_cli =
            Cli::try_parse_from(["baro-gui", "--demo", "--no-tray", "--tray-readout", "cpu"])
                .expect("cpu tray cli");
        assert!(cpu_cli.no_tray);
        assert_eq!(cpu_cli.tray_readout, TrayReadoutMode::CpuPercent);
        let cpu_plan = build_launch_plan(&cpu_cli, &registry, None).expect("cpu tray plan");
        assert_eq!(cpu_plan.state.tray_readout, TrayReadoutMode::CpuPercent);

        let power_cli = Cli::try_parse_from(["baro-gui", "--demo", "--tray-readout", "power"])
            .expect("power tray cli");
        assert_eq!(power_cli.tray_readout, TrayReadoutMode::PowerWatts);
        let power_plan = build_launch_plan(&power_cli, &registry, None).expect("power tray plan");
        assert_eq!(power_plan.state.tray_readout, TrayReadoutMode::PowerWatts);

        let hud_cli = Cli::try_parse_from(["baro-gui", "--demo", "--hud"]).expect("hud cli");
        assert_eq!(startup_overlay_flags_with(&hud_cli, false), (true, false));
        assert_eq!(startup_overlay_flags_with(&hud_cli, true), (true, true));

        let ctl_cli =
            Cli::try_parse_from(["baro-gui", "--demo", "--tray-control-stdin"]).expect("ctl cli");
        assert_eq!(startup_overlay_flags_with(&ctl_cli, false), (false, true));
        assert!(
            Cli::try_parse_from(["baro-gui", "--debug-state", "--tray-control-stdin"]).is_err(),
            "--tray-control-stdin must conflict with --debug-state"
        );
        assert!(
            Cli::try_parse_from([
                "baro-gui",
                "--open-report",
                "/tmp/report.json",
                "--tray-control-stdin",
            ])
            .is_err(),
            "--tray-control-stdin must conflict with --open-report"
        );
    }

    #[test]
    fn open_report_and_markers_file_cli_flags_build_offline_and_annotated_plans() {
        use baro_core::report::{
            HostAlias, IncidentReport, ReportBuildOptions, save_incident_report_file,
        };

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-main-cli-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let report_path = dir.join("saved.json");
        let report = IncidentReport::from_snapshots(
            &[],
            None,
            ReportBuildOptions {
                host_alias: HostAlias::new("offline-host").expect("alias"),
                ..ReportBuildOptions::default()
            },
        )
        .expect("report");
        let _ = save_incident_report_file(&report_path, &report).expect("save");

        let registry = HostRegistry::default();
        let open_cli = Cli::try_parse_from([
            "baro-gui",
            "--open-report",
            report_path.to_str().expect("utf8"),
        ])
        .expect("open-report cli");
        let open_plan = build_launch_plan(&open_cli, &registry, None).expect("offline plan");
        assert!(matches!(open_plan.source, LaunchSourcePlan::OfflineReport));
        assert!(open_plan.state.is_report_modal_open());
        assert!(open_plan.state.is_report_reopened());
        assert_eq!(
            open_plan
                .state
                .report_preview()
                .map(|r| r.host_alias.as_str()),
            Some("offline-host")
        );

        let markers_path = dir.join("markers.ndjson");
        std::fs::write(
            &markers_path,
            "{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"job-1\",\"kind\":\"start\",\"timestamp_ms\":1000}\nnot-json\n",
        )
        .expect("write markers");

        let demo_cli = Cli::try_parse_from([
            "baro-gui",
            "--demo",
            "--markers-file",
            markers_path.to_str().expect("utf8"),
        ])
        .expect("markers cli");
        let demo_plan = build_launch_plan(&demo_cli, &registry, None).expect("demo markers plan");
        assert_eq!(demo_plan.state.markers().len(), 1);
        assert_eq!(demo_plan.state.markers().rejected_malformed_total(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_uri_and_debug_state_cli_flags_validate_and_route_hosts() {
        let registry = HostRegistry::default();
        let uri_cli = Cli::try_parse_from([
            "baro-gui",
            "--demo-multi-host",
            "--debug-state",
            "baro://host/linux-ml?lens=Compute&workload=oap:demo-1",
        ])
        .expect("uri cli");
        assert!(uri_cli.debug_state);
        assert_eq!(startup_overlay_flags(&uri_cli), (false, true));
        let cfg = debug_state_config_for_cli(&uri_cli, None).expect("debug cfg");
        assert!(cfg.one_shot);
        let plan = build_launch_plan(&uri_cli, &registry, None).expect("uri plan");
        assert_eq!(plan.state.active_host_index(), 1);
        assert_eq!(
            plan.initial_handoff
                .as_ref()
                .and_then(|req| req.lens.as_deref()),
            Some("Compute")
        );

        assert!(
            Cli::try_parse_from(["baro-gui", "baro://user@host/linux-ml"]).is_err(),
            "userinfo must be rejected at CLI parse time"
        );
        assert!(
            Cli::try_parse_from([
                "baro-gui",
                "--open-report",
                "/tmp/report.json",
                "baro://host/linux-ml",
            ])
            .is_err(),
            "--open-report must conflict with handoff URI"
        );
    }

    #[test]
    fn offline_runtime_skips_url_queue_and_macos_exit_directive_propagates_fatal_errors() {
        let err_slot = Arc::new(Mutex::new(None));
        let (offline_rt, offline_queue) = build_app_runtime(true, Arc::clone(&err_slot));
        assert!(offline_queue.is_none());
        assert!(offline_rt.borrow().url_queue.is_none());
        assert_eq!(offline_rt.borrow().pending_handoff_urls.len(), 0);
        assert!(offline_rt.borrow().session_kind == RuntimeSessionKind::OfflineReport);

        let (live_rt, live_queue) = build_app_runtime(false, err_slot);
        assert!(live_queue.is_some());
        assert!(live_rt.borrow().url_queue.is_some());
        assert!(live_rt.borrow().session_kind == RuntimeSessionKind::Live);

        assert_eq!(
            exit_directive_for_error(false, true),
            AppExitDirective::QuitNormally
        );
        assert_eq!(
            exit_directive_for_error(true, false),
            AppExitDirective::QuitNormally
        );
        assert_eq!(
            exit_directive_for_error(true, true),
            AppExitDirective::TerminateNonZeroOnMacos
        );
    }
}
