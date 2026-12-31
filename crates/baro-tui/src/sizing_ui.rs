//! Borderless, keyboard-driven TUI Hardware Sizing panel (`S`), crisp down to narrow panes.

use std::cell::Cell;
use std::io;
use std::sync::mpsc;
use std::thread;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use baro_core::diagnostics::format_utc_timestamp_ms;
use baro_core::sim::SimScenario;
use baro_core::sizing::{
    RollupTier, SizingLoadState, SizingReport, SizingVerdictLevel, SizingWindow,
};

use crate::app::AppState;
use crate::theme::ThemePalette;
use crate::ui::{render_hairline, truncate, wrap_lines};
use crate::ui_manage::{render_modal_footer, render_modal_header, split_modal_chrome};

/// Background query request handed from `AppState` to `SizingWorker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizingRequest {
    pub generation: u64,
    pub window: SizingWindow,
}

/// Interactive state for the TUI Hardware Sizing modal (`S`).
#[derive(Debug, Clone, Default)]
pub struct SizingUiState {
    pub load: SizingLoadState,
    pub scroll: usize,
    pub pending: Option<SizingRequest>,
    max_scroll: Cell<usize>,
}

impl SizingUiState {
    /// Maximum vertical scroll offset computed by the most recent render pass.
    #[must_use]
    pub fn max_scroll(&self) -> usize {
        self.max_scroll.get()
    }

    /// Loads `window` either synchronously from demo data or via the background SQLite worker.
    pub fn request_load(&mut self, window: SizingWindow, demo_scenario: Option<SimScenario>) {
        self.scroll = 0;
        self.max_scroll.set(0);
        if let Some(scenario) = demo_scenario {
            self.pending = None;
            self.load.show_demo(scenario, window);
        } else {
            let generation = self.load.begin_live_load(window);
            self.pending = Some(SizingRequest { generation, window });
        }
    }

    /// Consumes a queued worker request when one is waiting.
    pub fn take_job(&mut self) -> Option<SizingRequest> {
        self.pending.take()
    }

    /// Moves vertical scroll offset by `delta`, clamped to `[0, max_scroll]`.
    pub fn scroll_by(&mut self, delta: isize) {
        let max = self.max_scroll.get();
        self.scroll = self.scroll.min(max).saturating_add_signed(delta).min(max);
    }
}

/// Outcome of handling one keyboard event while `InputMode::Sizing` is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizingKeyOutcome {
    Ignore,
    Redraw,
    Close,
    Quit,
    SelectWindow(SizingWindow),
    Refresh,
}

/// Handles keyboard input inside the Hardware Sizing view.
#[must_use]
pub fn handle_sizing_key(ui: &mut SizingUiState, key: KeyEvent) -> SizingKeyOutcome {
    if key.kind == KeyEventKind::Release {
        return SizingKeyOutcome::Ignore;
    }
    let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
    if !plain {
        return SizingKeyOutcome::Ignore;
    }
    let is_press = key.kind == KeyEventKind::Press;
    match key.code {
        KeyCode::Esc | KeyCode::Char('S') if is_press => SizingKeyOutcome::Close,
        KeyCode::Char('q') if is_press => SizingKeyOutcome::Quit,
        KeyCode::Char('2') if is_press => SizingKeyOutcome::SelectWindow(SizingWindow::Hours48),
        KeyCode::Char('7') if is_press => SizingKeyOutcome::SelectWindow(SizingWindow::Days7),
        KeyCode::Char('3') if is_press => SizingKeyOutcome::SelectWindow(SizingWindow::Days30),
        KeyCode::Char('r') if is_press => SizingKeyOutcome::Refresh,
        KeyCode::Down | KeyCode::Char('j') => {
            ui.scroll_by(1);
            SizingKeyOutcome::Redraw
        }
        KeyCode::Up | KeyCode::Char('k') => {
            ui.scroll_by(-1);
            SizingKeyOutcome::Redraw
        }
        _ => SizingKeyOutcome::Ignore,
    }
}

fn verdict_style(verdict: SizingVerdictLevel, palette: &ThemePalette) -> Style {
    match verdict {
        SizingVerdictLevel::UpgradeRecommended => Style::default().fg(palette.stall),
        SizingVerdictLevel::Watch => Style::default().fg(palette.pressure),
        SizingVerdictLevel::Headroom | SizingVerdictLevel::InsufficientData => {
            Style::default().fg(palette.text_secondary)
        }
    }
}

/// Builds calm, borderless lines for the Hardware Sizing body (shared by renderer and tests).
#[must_use]
pub fn build_sizing_lines(
    ui: &SizingUiState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let muted = Style::default().fg(palette.text_secondary);
    let fg = Style::default().fg(palette.text_primary);
    let stall = Style::default().fg(palette.stall);
    let section = muted.add_modifier(Modifier::BOLD);
    let tab = |active: bool, label: &'static str| {
        if active {
            Span::styled(
                format!("[{label}]"),
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(format!(" {label} "), muted)
        }
    };
    lines.push(Line::from(vec![
        Span::styled(" Window  ", muted),
        tab(ui.load.window == SizingWindow::Hours48, "2:48h"),
        Span::raw(" "),
        tab(ui.load.window == SizingWindow::Days7, "7:7d"),
        Span::raw(" "),
        tab(ui.load.window == SizingWindow::Days30, "3:30d"),
    ]));

    if ui.load.loading {
        lines.push(Line::raw(""));
        lines.push(Line::styled(" Loading local SQLite rollup history…", muted));
        return lines;
    }
    if let Some(ref err) = ui.load.error {
        lines.push(Line::raw(""));
        for wrapped in wrap_lines(" ", &format!("Error: {err}"), width) {
            lines.push(Line::styled(wrapped, stall));
        }
        return lines;
    }
    let Some(ref report) = ui.load.report else {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            " No report loaded yet. Press [r] to refresh.",
            muted,
        ));
        return lines;
    };

    let tier = report.tier.map_or("none", RollupTier::as_str);
    let host = report
        .host
        .as_ref()
        .map_or("local host", |h| h.host_id.as_str());
    let event_word = if report.event_count == 1 {
        "event"
    } else {
        "events"
    };
    lines.push(Line::styled(
        truncate(
            &format!(
                " {host} · tier {tier} · {} buckets · {} {event_word}",
                report.bucket_count, report.event_count
            ),
            width,
        ),
        muted,
    ));
    lines.push(Line::raw(""));

    if report.bucket_count == 0 {
        for wrapped in wrap_lines(
            " ",
            "Insufficient data in this window. Keep barod running to accumulate 10s, 1m, and 5m rollups.",
            width,
        ) {
            lines.push(Line::styled(wrapped, muted));
        }
        return lines;
    }

    append_report_sections(&mut lines, report, width, palette, fg, section);
    lines
}

fn append_report_sections(
    lines: &mut Vec<Line<'static>>,
    report: &SizingReport,
    width: usize,
    palette: &ThemePalette,
    fg: Style,
    section: Style,
) {
    for finding in &report.findings {
        let head = format!(" {:<8} {:<19}", finding.subsystem, finding.verdict.label());
        lines.push(Line::from(vec![Span::styled(
            head,
            verdict_style(finding.verdict, palette),
        )]));
        for wrapped in wrap_lines("   ", &finding.summary, width) {
            lines.push(Line::styled(wrapped, fg));
        }
    }

    if !report.top_cgroups.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled(" Top cgroups", section));
        for cg in &report.top_cgroups {
            let cpu_p95 = cg.cpu_pct.map_or(0.0, |p| p.p95);
            let row = format!(
                "   {}  p95 {cpu_p95:.0}%  peak {:.1} GiB  OOM {}",
                cg.path, cg.memory_peak_gib, cg.oom_kills_total
            );
            lines.push(Line::styled(truncate(&row, width), fg));
        }
    }

    if !report.events.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled(" Recent events", section));
        for ev in report.events.iter().take(10) {
            let row = format!(
                "   {}  {}  {}",
                format_utc_timestamp_ms(ev.ts_ms),
                ev.kind,
                ev.detail
            );
            lines.push(Line::styled(truncate(&row, width), fg));
        }
    }
}

/// Renders the borderless Hardware Sizing overlay panel using hairline dividers only.
pub fn render_sizing_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    ui: &SizingUiState,
    palette: &ThemePalette,
) {
    if area.width < 10 || area.height < 5 {
        return;
    }
    let width = usize::from(area.width);
    let chrome = split_modal_chrome(area);
    let suffix = ui
        .load
        .report
        .as_ref()
        .map(|r| format!("  {} · {}", r.window_label, r.overall.label()));
    if let Some(hdr) = chrome.hdr {
        render_modal_header(frame, hdr, "Hardware sizing", suffix.as_deref(), palette);
    }
    if let Some(top_rule) = chrome.top_rule {
        render_hairline(frame, top_rule, palette);
    }

    let lines = build_sizing_lines(ui, width, palette);
    let vp_rows = usize::from(chrome.body.height).max(1);
    let max_scroll = lines.len().saturating_sub(vp_rows);
    ui.max_scroll.set(max_scroll);
    let clamped_scroll = ui.scroll.min(max_scroll);
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(clamped_scroll)
        .take(vp_rows)
        .collect();
    frame.render_widget(Paragraph::new(visible), chrome.body);

    if let Some(bot_rule) = chrome.bot_rule {
        render_hairline(frame, bot_rule, palette);
    }
    let footer_candidates = [
        " [2] 48h  [7] 7d  [3] 30d  [r] Refresh  [j/k] Scroll  [S/Esc] Close",
        " [2]48h [7]7d [3]30d [r]Ref [j/k]Scroll [Esc]Close",
        " [2/7/3]Win [r]Ref [j/k] [Esc]",
    ];
    let footer = footer_candidates
        .into_iter()
        .find(|s| s.chars().count() <= width)
        .unwrap_or(" [Esc]");
    if let Some(ftr) = chrome.ftr {
        render_modal_footer(frame, ftr, footer, palette);
    }
}

struct SizingResult {
    generation: u64,
    outcome: Result<SizingReport, String>,
}

/// Non-blocking background worker loading local SQLite sizing rollups for the TUI.
#[derive(Debug)]
pub struct SizingWorker {
    job_tx: mpsc::Sender<SizingRequest>,
    result_rx: mpsc::Receiver<SizingResult>,
}

impl SizingWorker {
    /// Starts the background `"baro-tui-sizing"` worker thread.
    ///
    /// # Errors
    /// Returns an error if the OS refuses to spawn the thread.
    pub fn spawn() -> io::Result<Self> {
        let (job_tx, job_rx) = mpsc::channel::<SizingRequest>();
        let (result_tx, result_rx) = mpsc::channel::<SizingResult>();
        thread::Builder::new()
            .name(String::from("baro-tui-sizing"))
            .spawn(move || {
                while let Ok(mut job) = job_rx.recv() {
                    // Collapse rapid window switches into the newest request.
                    while let Ok(newer) = job_rx.try_recv() {
                        job = newer;
                    }
                    let outcome =
                        barod::rollup_store::query_default_sizing_report(job.window, None)
                            .map_err(|err| err.to_string());
                    if result_tx
                        .send(SizingResult {
                            generation: job.generation,
                            outcome,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self { job_tx, result_rx })
    }

    /// Sends queued requests and applies finished reports; returns whether the view changed.
    pub fn pump(&self, state: &mut AppState) -> bool {
        let mut changed = false;
        if let Some(job) = state.sizing.take_job()
            && self.job_tx.send(job).is_err()
        {
            state.sizing.load.loading = false;
            state.sizing.load.error = Some(String::from(
                "Sizing worker stopped unexpectedly. Close and reopen to try again.",
            ));
            changed = true;
        }
        while let Ok(result) = self.result_rx.try_recv() {
            changed |= state
                .sizing
                .load
                .apply_result(result.generation, result.outcome);
        }
        changed
    }
}
