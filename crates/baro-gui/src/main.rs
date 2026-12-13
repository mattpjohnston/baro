#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use baro_collectors::NativeCollector;
use baro_core::collector::Collector;
use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::theme::{BaroThemeTokens, parse_ghostty_theme_tokens};
use baro_core::types::HostId;
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use barod::client::{MultiHostManager, PeerSpec, default_hosts_registry_path, load_host_registry};
use barod::server::{default_socket_path, default_tcp_addr};
use clap::{Parser, ValueEnum};
use gpui::{Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_platform::application;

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
#[command(name = "baro-gui", about = "Native GPU system & workload monitor")]
// REASON(2026-12-13): Clap CLI flags map directly to independent command-line switches.
#[allow(clippy::struct_excessive_bools)]
struct Cli {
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

    /// Populate three simulated hosts (`mbp-m4`, `linux-ml`, `win-gaming`).
    #[arg(long)]
    demo_multi_host: bool,

    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, default_value_t = CliScenario::Ml)]
    demo_scenario: CliScenario,

    /// Built-in color theme (`dark` or `daylight`).
    #[arg(long, value_enum, default_value_t = GuiThemeMode::Dark)]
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
}

fn load_custom_tokens(cli: &Cli) -> Result<Option<BaroThemeTokens>, Box<dyn std::error::Error>> {
    let Some(path) = &cli.theme_file else {
        return Ok(None);
    };
    let text = fs::read_to_string(path)?;
    let parsed = parse_ghostty_theme_tokens(&text)?;
    Ok(Some(parsed))
}

fn build_state_and_source(
    cli: &Cli,
    custom_tokens: Option<BaroThemeTokens>,
) -> Result<(GuiState, TelemetrySource), Box<dyn std::error::Error>> {
    let tick_ms = cli.tick_ms.max(100);
    if cli.demo_multi_host {
        let (slots, mut sims) = demo_multi_host_collectors();
        let mut state = GuiState::with_peers(slots, 0, cli.theme, cli.density, custom_tokens);
        preseed_demo_multi(&mut state, &mut sims, 120);
        return Ok((
            state,
            TelemetrySource::DemoMulti {
                hosts: sims,
                tick_ms,
                last_tick: Instant::now(),
            },
        ));
    }

    if cli.demo {
        let mut sim = SimCollector::with_scenario(7, cli.demo_scenario.into());
        let preseed = sim.preseed_history(120);
        let label = HostId::new("demo-host")?;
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
        return Ok((
            state,
            TelemetrySource::LocalSingle {
                collector: Box::new(sim),
                tick_ms,
                last_tick: Instant::now(),
            },
        ));
    }

    if cli.no_autostart && cli.host.is_none() && cli.peers.is_empty() {
        let mut native = NativeCollector::new();
        let first = native.collect()?;
        let label = first.host.id.clone();
        let mut state = GuiState::with_peers(
            vec![(label, PeerStatus::Local)],
            0,
            cli.theme,
            cli.density,
            custom_tokens,
        );
        state.push_local_snapshot(first);
        return Ok((
            state,
            TelemetrySource::LocalSingle {
                collector: Box::new(native),
                tick_ms,
                last_tick: Instant::now(),
            },
        ));
    }

    let registry = load_host_registry(&default_hosts_registry_path())?;
    let plan = build_live_peer_specs(cli, &registry)?;
    let state = GuiState::with_peers(
        plan.initial_slots,
        plan.active_idx,
        cli.theme,
        cli.density,
        custom_tokens,
    );
    let manager = MultiHostManager::start(plan.specs);
    Ok((state, TelemetrySource::LiveMulti(manager)))
}

struct LivePeerPlan {
    specs: Vec<PeerSpec>,
    initial_slots: Vec<(HostId, PeerStatus)>,
    active_idx: usize,
}

fn build_live_peer_specs(
    cli: &Cli,
    registry: &HostRegistry,
) -> Result<LivePeerPlan, Box<dyn std::error::Error>> {
    let tick_ms = cli.tick_ms.max(100);
    let local_label = HostId::new("local")?;

    let mut labels = vec![local_label.clone()];
    let mut specs = vec![PeerSpec::LocalDaemonOrFallback {
        label: local_label,
        socket_path: default_socket_path(),
        tcp_fallback: Some(format!("tcp://{}", default_tcp_addr())),
        autostart: !cli.no_autostart,
        tick_ms,
    }];
    let mut statuses = vec![PeerStatus::Local];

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

    let initial_slots = labels.into_iter().zip(statuses).collect();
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
    registry: &HostRegistry,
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
    registry: &HostRegistry,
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let custom_tokens = load_custom_tokens(&cli)?;
    let (state, source) = build_state_and_source(&cli, custom_tokens)?;
    let mut state_opt = Some(state);
    let mut source_opt = Some(source);

    application().run(move |cx| {
        let Some(init_state) = state_opt.take() else {
            return;
        };
        let Some(init_source) = source_opt.take() else {
            return;
        };

        let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(gpui::SharedString::from("Baro")),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                focus: true,
                ..Default::default()
            },
            |window, cx| cx.new(|cx| BaroGuiView::new(init_state, init_source, window, cx)),
        )
        .detach_and_log_err(cx);

        cx.on_window_closed(|cx, _window_id| {
            cx.quit();
        })
        .detach();
        cx.activate(true);
    });

    Ok(())
}
