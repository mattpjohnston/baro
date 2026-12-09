use std::io::{self, Write};
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use baro_collectors::NativeCollector;
use baro_core::collector::Collector;
use baro_core::sim::SimCollector;
use baro_tui::app::{AppState, LoopAction};
use baro_tui::theme::ThemeKind;
use baro_tui::ui;

#[derive(Debug, Parser)]
#[command(name = "baro", about = "Calm system & workload monitor")]
struct Cli {
    /// Use deterministic simulated telemetry instead of live OS counters.
    #[arg(long)]
    demo: bool,

    /// Collect one snapshot and exit immediately.
    #[arg(long)]
    once: bool,

    /// Emit JSON snapshot to stdout (pair with --once).
    #[arg(long)]
    json: bool,

    /// Color theme for the TUI.
    #[arg(long, value_enum, default_value_t = ThemeKind::Inherit)]
    theme: ThemeKind,

    /// Polling interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    tick_ms: u64,
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self)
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

    if cli.demo {
        let mut sim = SimCollector::new(7);
        let preseed = sim.preseed_history(120);
        if cli.once {
            if let Some(last) = preseed.last() {
                emit_once(last, cli.json)?;
            }
            return Ok(());
        }
        let state = AppState::with_history(preseed, cli.theme);
        run_tui(sim, state, cli.tick_ms.max(100))?;
    } else {
        let mut native = NativeCollector::new();
        // Capture initial baseline plus a brief delta sample so rates/CPU% start populated.
        let _ = native.collect()?;
        std::thread::sleep(Duration::from_millis(80));
        let first = native.collect()?;

        if cli.once {
            emit_once(&first, cli.json)?;
            return Ok(());
        }

        let mut state = AppState::new(cli.theme);
        state.push_snapshot(first);
        run_tui(native, state, cli.tick_ms.max(100))?;
    }

    Ok(())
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
            "baro {} ({}) CPU {:.0}% Mem avail {} GPUs {}",
            snapshot.host.id.as_str(),
            snapshot.host.os_name,
            snapshot.cpu.total_pct.value(),
            snapshot.memory.available.format_compact(),
            snapshot.gpus.len()
        )?;
    }
    Ok(())
}

fn run_tui(
    mut collector: impl Collector,
    mut state: AppState,
    tick_ms: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let tick_rate = Duration::from_millis(tick_ms);
    let mut last_tick = Instant::now();

    loop {
        terminal.draw(|frame| ui::render(frame, &state))?;

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if event::poll(timeout)?
            && let Event::Key(key) = event::read()?
            && state.handle_key(key) == LoopAction::Quit
        {
            break;
        }

        if last_tick.elapsed() >= tick_rate {
            if let Ok(snap) = collector.collect() {
                state.push_snapshot(snap);
            }
            last_tick = Instant::now();
        }
    }

    Ok(())
}
