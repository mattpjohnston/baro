use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use baro_collectors::NativeCollector;
use baro_core::collector::{Collector, HostSource, LocalHostSource};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::HostId;
use baro_tui::app::{AppState, LoopAction};
use baro_tui::theme::{ThemeKind, ThemePalette, parse_ghostty_theme};
use baro_tui::ui;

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
struct Cli {
    /// Use deterministic simulated telemetry instead of live OS counters.
    #[arg(long)]
    demo: bool,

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
    let palette = load_palette(&cli)?;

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
        run_tui(
            LocalHostSource::new(host_id, sim),
            state,
            cli.tick_ms.max(100),
            false,
        )?;
    } else {
        let mut native = NativeCollector::new();
        if cli.once {
            // Two short samples give `--once` populated CPU/disk/network delta rates.
            let _ = native.collect()?;
            std::thread::sleep(Duration::from_millis(80));
            let snap = native.collect()?;
            emit_once(&snap, cli.json)?;
            return Ok(());
        }

        // Paint frame 0 immediately without sleeping so TUI startup stays fast; collect first delta at 150ms.
        let first = native.collect()?;
        let host_id = first.host.id.clone();
        let mut state = AppState::with_palette(palette);
        state.push_snapshot(first);
        run_tui(
            LocalHostSource::new(host_id, native),
            state,
            cli.tick_ms.max(100),
            true,
        )?;
    }

    Ok(())
}

fn load_palette(cli: &Cli) -> Result<ThemePalette, Box<dyn std::error::Error>> {
    if let Some(path) = &cli.theme_file {
        let text = fs::read_to_string(path)?;
        let parsed = parse_ghostty_theme(&text)?;
        return Ok(parsed);
    }
    Ok(ThemePalette::from_kind(cli.theme))
}

fn emit_once(
    snapshot: &baro_core::types::SystemSnapshot,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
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
