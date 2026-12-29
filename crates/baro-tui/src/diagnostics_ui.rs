//! Read-only host diagnostics view for the TUI (`d` from the dashboard or the host switcher).
//!
//! Shows the same shared `baro.diagnostics.v1` facts as `baro diagnose` and the desktop drawer:
//! service health, per-metric availability, bounded redacted Baro logs, the capability note and
//! recovery guidance. Live reports come from a worker thread; demo sessions build them locally.

use std::cell::Cell;
use std::fmt::Write as _;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use baro_core::diagnostics::{
    DiagnosticLogEntry, DiagnosticTone, DiagnosticsReport, LogLevel, MetricDiagnosis,
    MetricDiagnosticStatus, MetricId, redact_diagnostic_text, safe_target_label,
};
use baro_core::hosts::HostRegistry;
use barod::diagnostics::{DiagnoseRequest, DiagnosticsCancelSlot, diagnose_cancellable};

use crate::app::AppState;
use crate::theme::ThemePalette;
use crate::ui::{display_width, pad_right, render_hairline, truncate, truncate_left, wrap_lines};
use crate::ui_manage::{render_modal_header, split_modal_chrome};

/// Longest log filter the view accepts; longer queries cannot match a bounded log message.
const MAX_FILTER_CHARS: usize = 64;
/// Width of the label column shared by health rows and metric names.
const LABEL_COL: usize = 20;
/// Width of the metric status column in the wide layout.
const STATUS_COL: usize = 26;
/// Narrowest body that keeps metric status and detail on one row.
const WIDE_MIN_COLS: usize = 84;

/// Where diagnostics were opened from, so closing returns there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagnosticsOrigin {
    #[default]
    Dashboard,
    HostSwitcher,
    FleetOverview,
}

/// What the view should highlight when the first report arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagnosticsFocus {
    /// Start at the top with service health.
    #[default]
    Overview,
    /// Opened from a reading: highlight and scroll to the first metric without a fresh value.
    MissingMetric,
}

/// One blocking diagnose call handed to the worker thread.
#[derive(Debug, Clone)]
pub struct DiagnosticsJob {
    pub generation: u64,
    pub request: DiagnoseRequest,
    pub registry: HostRegistry,
    pub cancel: Arc<AtomicBool>,
}

/// Worker answer tagged with its request generation so superseded answers are dropped.
#[derive(Debug, Clone)]
pub struct DiagnosticsResult {
    pub generation: u64,
    pub outcome: Result<DiagnosticsReport, String>,
}

/// Outcome of a key press inside the diagnostics view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsKeyOutcome {
    Ignore,
    Redraw,
    Refresh,
    Close,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anchor {
    Metric,
    Logs,
}

#[derive(Debug, Clone, Copy, Default)]
struct Viewport {
    scroll: usize,
    max_scroll: usize,
    page_rows: usize,
}

/// Keyboard state for the diagnostics view; the report itself is shared domain data.
#[derive(Debug, Default)]
pub struct DiagnosticsUiState {
    origin_key: Option<String>,
    endpoint_fingerprint: Option<String>,
    host_label: String,
    display_label: String,
    origin: DiagnosticsOrigin,
    focus: DiagnosticsFocus,
    focused_metric: Option<MetricId>,
    report: Option<DiagnosticsReport>,
    error: Option<String>,
    loading: bool,
    generation: u64,
    pending_job: Option<DiagnosticsJob>,
    cancel_slot: DiagnosticsCancelSlot,
    filter: String,
    editing_filter: bool,
    viewport: Cell<Viewport>,
    anchor: Cell<Option<Anchor>>,
}

impl DiagnosticsUiState {
    /// Resets the view for `host_label`, cancelling any in-flight call and advancing generation.
    pub fn open(&mut self, host_label: &str, origin: DiagnosticsOrigin, focus: DiagnosticsFocus) {
        self.open_with_display_label(host_label, host_label, origin, focus);
    }

    /// Resets the view with a separate redacted display label (used for ad-hoc CLI URIs whose
    /// internal peer slot label contains a derived hostname or pairing endpoint-ID prefix).
    pub fn open_with_display_label(
        &mut self,
        host_label: &str,
        display_label: &str,
        origin: DiagnosticsOrigin,
        focus: DiagnosticsFocus,
    ) {
        self.cancel_slot.cancel();
        *self = Self {
            origin_key: None,
            endpoint_fingerprint: None,
            host_label: host_label.to_owned(),
            display_label: display_label.to_owned(),
            origin,
            focus,
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }

    /// Resets the view with an explicit peer origin key and endpoint fingerprint so refreshes
    /// never conflate distinct peers or silently retarget a replaced saved host.
    pub fn open_with_target(
        &mut self,
        origin_key: &str,
        endpoint_fingerprint: Option<String>,
        host_label: &str,
        display_label: &str,
        origin: DiagnosticsOrigin,
        focus: DiagnosticsFocus,
    ) {
        self.cancel_slot.cancel();
        *self = Self {
            origin_key: Some(origin_key.to_owned()),
            endpoint_fingerprint,
            host_label: host_label.to_owned(),
            display_label: display_label.to_owned(),
            origin,
            focus,
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }

    /// Cancels any in-flight or queued background call when closing the view.
    pub fn close(&mut self) {
        self.cancel_slot.cancel();
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
        self.pending_job = None;
        self.editing_filter = false;
    }

    /// Explicit peer origin key captured when opening the view, if available.
    #[must_use]
    pub fn origin_key(&self) -> Option<&str> {
        self.origin_key.as_deref()
    }

    /// Endpoint fingerprint captured when opening the view, if available.
    #[must_use]
    pub fn endpoint_fingerprint(&self) -> Option<&str> {
        self.endpoint_fingerprint.as_deref()
    }

    /// Raw peer label used internally to look up the peer slot.
    #[must_use]
    pub fn host_label(&self) -> &str {
        &self.host_label
    }

    /// Redacted host label safe for every rendered header and loading status line.
    #[must_use]
    pub fn display_host_label(&self) -> String {
        self.report.as_ref().map_or_else(
            || safe_target_label(&self.display_label),
            |r| r.client.target_label.clone(),
        )
    }

    /// Where the view was opened from.
    #[must_use]
    pub const fn origin(&self) -> DiagnosticsOrigin {
        self.origin
    }

    /// Whether a diagnose call is still running.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading
    }

    /// Latest report, kept visible while a refresh runs.
    #[must_use]
    pub const fn report(&self) -> Option<&DiagnosticsReport> {
        self.report.as_ref()
    }

    /// Last failure to produce a report, if any.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Current log filter text.
    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Whether keystrokes currently edit the log filter.
    #[must_use]
    pub const fn is_editing_filter(&self) -> bool {
        self.editing_filter
    }

    /// Metric highlighted because diagnostics were opened from a reading.
    #[must_use]
    pub const fn focused_metric(&self) -> Option<MetricId> {
        self.focused_metric
    }

    /// Current scroll offset in body rows.
    #[must_use]
    pub fn scroll(&self) -> usize {
        self.viewport.get().scroll
    }

    /// Queues a live diagnose call; cancels any prior call while keeping the last report visible.
    pub fn request_live(&mut self, request: DiagnoseRequest, registry: HostRegistry) {
        let cancel = self.cancel_slot.arm();
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.error = None;
        self.pending_job = Some(DiagnosticsJob {
            generation: self.generation,
            request,
            registry,
            cancel,
        });
    }

    /// Shows a locally built report (demo sessions), superseding any call in flight.
    pub fn show_report(&mut self, report: DiagnosticsReport) {
        self.cancel_slot.cancel();
        self.generation = self.generation.wrapping_add(1);
        self.pending_job = None;
        self.apply_outcome(Ok(report));
    }

    /// Shows why no report could be produced, superseding any call in flight.
    pub fn show_error(&mut self, message: impl Into<String>) {
        self.cancel_slot.cancel();
        self.generation = self.generation.wrapping_add(1);
        self.pending_job = None;
        self.apply_outcome(Err(message.into()));
    }

    /// Hands the queued diagnose call to the worker.
    pub fn take_job(&mut self) -> Option<DiagnosticsJob> {
        self.pending_job.take()
    }

    /// Applies a worker answer; returns `false` for superseded answers.
    pub fn apply_result(&mut self, result: DiagnosticsResult) -> bool {
        if !self.loading || result.generation != self.generation {
            return false;
        }
        self.apply_outcome(result.outcome);
        true
    }

    fn apply_outcome(&mut self, outcome: Result<DiagnosticsReport, String>) {
        self.loading = false;
        match outcome {
            Ok(report) => {
                // Resolve focus once so a refresh never moves the reader.
                if self.report.is_none() && self.focus == DiagnosticsFocus::MissingMetric {
                    self.focused_metric = first_missing_metric(&report);
                    if self.focused_metric.is_some() {
                        self.anchor.set(Some(Anchor::Metric));
                    }
                }
                self.report = Some(report);
                self.error = None;
            }
            Err(message) => self.error = Some(redact_diagnostic_text(&message)),
        }
    }

    /// Handles one key press while the view is open.
    pub fn handle_key(&mut self, key: KeyEvent) -> DiagnosticsKeyOutcome {
        if key.kind == KeyEventKind::Release {
            return DiagnosticsKeyOutcome::Ignore;
        }
        if self.editing_filter
            && key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('u')
        {
            self.filter.clear();
            self.anchor.set(Some(Anchor::Logs));
            return DiagnosticsKeyOutcome::Redraw;
        }
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain {
            return DiagnosticsKeyOutcome::Ignore;
        }
        if self.editing_filter {
            return self.handle_filter_key(key.code);
        }
        let is_press = key.kind == KeyEventKind::Press;
        let page = isize::try_from(self.viewport.get().page_rows.max(1)).unwrap_or(isize::MAX);
        match key.code {
            KeyCode::Esc if is_press => {
                if self.filter.is_empty() {
                    return DiagnosticsKeyOutcome::Close;
                }
                self.filter.clear();
                DiagnosticsKeyOutcome::Redraw
            }
            KeyCode::Char('q') if is_press => DiagnosticsKeyOutcome::Quit,
            KeyCode::Char('r' | 'R') if is_press => DiagnosticsKeyOutcome::Refresh,
            KeyCode::Char('/') if is_press => {
                self.editing_filter = true;
                self.anchor.set(Some(Anchor::Logs));
                DiagnosticsKeyOutcome::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::PageDown => self.scroll_by(page),
            KeyCode::PageUp => self.scroll_by(-page),
            KeyCode::Home | KeyCode::Char('g') => self.scroll_by(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.scroll_by(isize::MAX),
            _ => DiagnosticsKeyOutcome::Ignore,
        }
    }

    fn handle_filter_key(&mut self, code: KeyCode) -> DiagnosticsKeyOutcome {
        match code {
            KeyCode::Esc => {
                self.filter.clear();
                self.editing_filter = false;
            }
            KeyCode::Enter => self.editing_filter = false,
            KeyCode::Backspace => {
                self.filter.pop();
            }
            KeyCode::Char(ch) if !ch.is_control() => {
                if self.filter.chars().count() < MAX_FILTER_CHARS {
                    self.filter.push(ch);
                }
            }
            _ => return DiagnosticsKeyOutcome::Ignore,
        }
        self.anchor.set(Some(Anchor::Logs));
        DiagnosticsKeyOutcome::Redraw
    }

    fn scroll_by(&self, delta: isize) -> DiagnosticsKeyOutcome {
        let mut vp = self.viewport.get();
        self.anchor.set(None);
        let next = vp.scroll.saturating_add_signed(delta).min(vp.max_scroll);
        if next == vp.scroll {
            return DiagnosticsKeyOutcome::Ignore;
        }
        vp.scroll = next;
        self.viewport.set(vp);
        DiagnosticsKeyOutcome::Redraw
    }

    /// Clamps the scroll offset to the rendered document and applies any pending anchor.
    fn settle_viewport(&self, layout: &BodyLayout, rows: usize) -> usize {
        let max_scroll = layout.lines.len().saturating_sub(rows);
        let mut vp = self.viewport.get();
        if let Some(anchor) = self.anchor.take() {
            match anchor {
                Anchor::Metric => {
                    if let Some(row) = layout.metric_row
                        && row + 2 > rows
                    {
                        // Keep one row of context above the focused metric when it falls below the fold.
                        vp.scroll = row.saturating_sub(1);
                    }
                }
                Anchor::Logs => {
                    if let Some(row) = layout.logs_row {
                        vp.scroll = row.saturating_sub(1);
                    }
                }
            }
        }
        vp.scroll = vp.scroll.min(max_scroll);
        vp.max_scroll = max_scroll;
        vp.page_rows = rows.saturating_sub(1).max(1);
        self.viewport.set(vp);
        vp.scroll
    }
}

/// First metric the reader expects but cannot see, else the first one without a fresh reading.
fn first_missing_metric(report: &DiagnosticsReport) -> Option<MetricId> {
    report
        .missing_metrics()
        .next()
        .or_else(|| {
            report
                .metrics
                .iter()
                .find(|m| m.status != MetricDiagnosticStatus::Available)
        })
        .map(|m| m.metric)
}

/// Background thread that runs blocking diagnose calls off the render loop.
#[derive(Debug)]
pub struct DiagnosticsWorker {
    job_tx: mpsc::Sender<DiagnosticsJob>,
    result_rx: mpsc::Receiver<DiagnosticsResult>,
}

impl DiagnosticsWorker {
    /// Starts the worker thread.
    ///
    /// # Errors
    /// Returns an error when the operating system refuses to start the thread.
    pub fn spawn() -> io::Result<Self> {
        let (job_tx, job_rx) = mpsc::channel::<DiagnosticsJob>();
        let (result_tx, result_rx) = mpsc::channel::<DiagnosticsResult>();
        thread::Builder::new()
            .name(String::from("baro-tui-diagnostics"))
            .spawn(move || {
                while let Ok(mut job) = job_rx.recv() {
                    // Repeated refreshes collapse into the newest request.
                    while let Ok(newer) = job_rx.try_recv() {
                        job = newer;
                    }
                    if job.cancel.load(Ordering::Acquire) {
                        continue;
                    }
                    let outcome =
                        diagnose_cancellable(&job.request, &job.registry, Some(&job.cancel))
                            .map_err(|e| e.0);
                    if job.cancel.load(Ordering::Acquire) {
                        continue;
                    }
                    let result = DiagnosticsResult {
                        generation: job.generation,
                        outcome,
                    };
                    if result_tx.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { job_tx, result_rx })
    }

    /// Sends any queued request and applies finished reports; returns whether the view changed.
    pub fn pump(&self, state: &mut AppState) -> bool {
        let mut changed = false;
        if let Some(job) = state.diagnostics.take_job()
            && self.job_tx.send(job).is_err()
        {
            state
                .diagnostics
                .show_error("Diagnostics stopped unexpectedly. Close and reopen to try again.");
            changed = true;
        }
        while let Ok(result) = self.result_rx.try_recv() {
            changed |= state.diagnostics.apply_result(result);
        }
        changed
    }
}

/// Rendered document plus the rows the view can jump to.
struct BodyLayout {
    lines: Vec<Line<'static>>,
    metric_row: Option<usize>,
    logs_row: Option<usize>,
}

const fn tone_color(tone: DiagnosticTone, palette: &ThemePalette) -> Color {
    match tone {
        DiagnosticTone::Normal => palette.text_primary,
        DiagnosticTone::Muted => palette.text_secondary,
        DiagnosticTone::Warning => palette.pressure,
        DiagnosticTone::Error => palette.stall,
    }
}

const fn level_color(level: LogLevel, palette: &ThemePalette) -> Color {
    match level {
        LogLevel::Info => palette.text_secondary,
        LogLevel::Warning => palette.pressure,
        LogLevel::Error => palette.stall,
    }
}

/// Renders the diagnostics view full-screen with hairline dividers and no boxed borders.
pub(crate) fn render_diagnostics(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &DiagnosticsUiState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    if let Some(hdr) = chrome.hdr {
        let status = if state.loading { "  checking…" } else { "" };
        let label = state.display_host_label();
        let suffix = format!("  host: {label}{status}");
        render_modal_header(frame, hdr, "Diagnostics", Some(&suffix), palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        frame.render_widget(Paragraph::new(footer_line(state, width, palette)), ftr);
    }
    let body = chrome.body;
    let layout = body_layout(state, usize::from(body.width), palette);
    let rows = usize::from(body.height);
    let offset = state.settle_viewport(&layout, rows);
    let visible: Vec<Line<'static>> = layout.lines.into_iter().skip(offset).take(rows).collect();
    frame.render_widget(Paragraph::new(visible), body);
}

fn footer_line(state: &DiagnosticsUiState, width: usize, palette: &ThemePalette) -> Line<'static> {
    let secondary = Style::default().fg(palette.text_secondary);
    if state.editing_filter {
        let prefix = " Filter logs: ";
        let suffix = if width >= 60 {
            "  (Enter keep, Esc clear)"
        } else {
            ""
        };
        let avail = width.saturating_sub(display_width(prefix) + display_width(suffix));
        let input = truncate_left(&format!("{}_", state.filter), avail);
        return Line::from(vec![
            Span::styled(prefix, Style::default().fg(palette.accent)),
            Span::styled(input, Style::default().fg(palette.text_primary)),
            Span::styled(suffix, secondary),
        ]);
    }
    let esc = if state.filter.is_empty() {
        "Close"
    } else {
        "Clear filter"
    };
    let short_esc = if state.filter.is_empty() {
        "Close"
    } else {
        "Clear"
    };
    let candidates = [
        format!(
            " [j/k] Scroll  [PgUp/PgDn] Page  [g/G] Top/end  [/] Filter logs  [r] Refresh  [Esc] {esc}"
        ),
        format!(" [j/k] Scroll  [/] Filter logs  [r] Refresh  [Esc] {esc}"),
        format!(" [j/k] [/]Filter [r]Refresh [Esc]{short_esc}"),
        String::from(" [j/k] [/]Filter [r]Refresh [Esc]"),
    ];
    let hint = candidates
        .iter()
        .find(|h| display_width(h) <= width)
        .cloned()
        .unwrap_or_else(|| truncate(" [Esc] Close", width));
    let mut spans = vec![Span::styled(hint.clone(), secondary)];
    if !state.filter.is_empty() {
        let shown = format!("  Filter: \"{}\"", state.filter);
        if display_width(&hint) + display_width(&shown) <= width {
            spans.push(Span::styled(shown, Style::default().fg(palette.accent)));
        }
    }
    Line::from(spans)
}

fn section_title(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    extra: &str,
    width: usize,
    palette: &ThemePalette,
) {
    if !lines.is_empty() {
        lines.push(Line::raw(""));
    }
    let head = truncate(&format!(" {title}"), width);
    let remain = width.saturating_sub(display_width(&head));
    let mut spans = vec![Span::styled(
        head,
        Style::default()
            .fg(palette.text_secondary)
            .add_modifier(Modifier::BOLD),
    )];
    if !extra.is_empty() && remain > 1 {
        spans.push(Span::styled(
            truncate(extra, remain),
            Style::default().fg(palette.text_secondary),
        ));
    }
    lines.push(Line::from(spans));
}

fn muted_lines(lines: &mut Vec<Line<'static>>, text: &str, width: usize, color: Color) {
    for row in wrap_lines(" ", text, width) {
        lines.push(Line::styled(row, Style::default().fg(color)));
    }
}

/// Lays `text` out beside fixed prefix spans, wrapping under the prefix; falls back to a
/// stacked layout when the prefix leaves too little room.
fn prefixed_rows(
    lines: &mut Vec<Line<'static>>,
    prefix: Vec<Span<'static>>,
    text: &str,
    text_style: Style,
    width: usize,
) {
    let prefix_w: usize = prefix.iter().map(|s| display_width(&s.content)).sum();
    let budget = width.saturating_sub(prefix_w);
    if budget < 12 {
        lines.push(Line::from(prefix));
        for row in wrap_lines("   ", text, width) {
            lines.push(Line::styled(row, text_style));
        }
        return;
    }
    let mut rows = wrap_lines("", text, budget).into_iter();
    let mut first = prefix;
    first.push(Span::styled(rows.next().unwrap_or_default(), text_style));
    lines.push(Line::from(first));
    for row in rows {
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(prefix_w)),
            Span::styled(row, text_style),
        ]));
    }
}

fn body_layout(state: &DiagnosticsUiState, width: usize, palette: &ThemePalette) -> BodyLayout {
    let mut layout = BodyLayout {
        lines: Vec::new(),
        metric_row: None,
        logs_row: None,
    };
    push_health(&mut layout.lines, state, width, palette);
    let Some(report) = state.report.as_ref() else {
        for title in ["Metrics", "Recovery", "Baro logs"] {
            section_title(&mut layout.lines, title, "", width, palette);
            muted_lines(
                &mut layout.lines,
                "Waiting for the report",
                width,
                palette.text_secondary,
            );
        }
        return layout;
    };
    let metrics_extra = report
        .metrics_provenance_label()
        .map_or_else(String::new, |prov| format!("  {prov}"));
    section_title(&mut layout.lines, "Metrics", &metrics_extra, width, palette);
    for diagnosis in &report.metrics {
        let focused = state.focused_metric == Some(diagnosis.metric);
        if focused {
            layout.metric_row = Some(layout.lines.len());
        }
        push_metric(&mut layout.lines, diagnosis, focused, width, palette);
    }
    if report.metrics.is_empty() {
        muted_lines(
            &mut layout.lines,
            "No metric readings were reported",
            width,
            palette.text_secondary,
        );
    }
    push_recovery(&mut layout.lines, report, width, palette);
    layout.logs_row = Some(layout.lines.len() + 1);
    push_logs(&mut layout.lines, report, &state.filter, width, palette);
    layout
}

fn push_health(
    lines: &mut Vec<Line<'static>>,
    state: &DiagnosticsUiState,
    width: usize,
    palette: &ThemePalette,
) {
    section_title(lines, "Service health", "", width, palette);
    if let Some(err) = state.error.as_deref() {
        muted_lines(
            lines,
            &format!("Could not diagnose: {err}"),
            width,
            palette.stall,
        );
    }
    let Some(report) = state.report.as_ref() else {
        if state.loading {
            let text = format!("Checking {}…", state.display_host_label());
            muted_lines(lines, &text, width, palette.text_secondary);
        }
        return;
    };
    for row in report.health_rows() {
        let label = Span::styled(
            format!(" {}", pad_right(row.label, LABEL_COL)),
            Style::default().fg(palette.text_secondary),
        );
        let style = Style::default().fg(tone_color(row.tone, palette));
        prefixed_rows(lines, vec![label], &row.value, style, width);
    }
    if let Some(note) = report.capability_note.as_deref() {
        let label = Span::styled(
            format!(" {}", pad_right("Note", LABEL_COL)),
            Style::default().fg(palette.text_secondary),
        );
        let style = Style::default().fg(palette.text_secondary);
        prefixed_rows(lines, vec![label], note, style, width);
    }
}

fn push_metric(
    lines: &mut Vec<Line<'static>>,
    diagnosis: &MetricDiagnosis,
    focused: bool,
    width: usize,
    palette: &ThemePalette,
) {
    let marker = if focused { "›" } else { " " };
    let mut label_style = Style::default().fg(palette.text_primary);
    if focused {
        label_style = label_style.add_modifier(Modifier::BOLD);
    }
    let status = diagnosis.status;
    let status_style = Style::default().fg(tone_color(status.tone(), palette));
    let detail_style = Style::default().fg(palette.text_secondary);
    let label = Span::styled(
        format!("{marker}{}", pad_right(diagnosis.metric.label(), LABEL_COL)),
        label_style,
    );
    if width >= WIDE_MIN_COLS {
        let status = Span::styled(pad_right(status.label(), STATUS_COL), status_style);
        prefixed_rows(
            lines,
            vec![label, status],
            &diagnosis.detail,
            detail_style,
            width,
        );
        return;
    }
    let status_budget = width.saturating_sub(LABEL_COL + 1);
    lines.push(Line::from(vec![
        label,
        Span::styled(truncate(status.label(), status_budget), status_style),
    ]));
    for row in wrap_lines("   ", &diagnosis.detail, width) {
        lines.push(Line::styled(row, detail_style));
    }
}

fn push_recovery(
    lines: &mut Vec<Line<'static>>,
    report: &DiagnosticsReport,
    width: usize,
    palette: &ThemePalette,
) {
    section_title(lines, "Recovery", "", width, palette);
    if report.recovery.is_empty() {
        muted_lines(lines, "No action needed", width, palette.text_secondary);
        return;
    }
    let secondary = Style::default().fg(palette.text_secondary);
    for step in &report.recovery {
        lines.push(Line::styled(
            truncate(&format!(" {}", step.summary), width),
            Style::default().fg(palette.text_primary),
        ));
        for row in wrap_lines("   ", &step.detail, width) {
            lines.push(Line::styled(row, secondary));
        }
        if !step.metrics.is_empty() {
            let names: Vec<&str> = step.metrics.iter().map(|m| m.label()).collect();
            for row in wrap_lines("   ", &format!("Affects {}", names.join(", ")), width) {
                lines.push(Line::styled(row, secondary));
            }
        }
    }
}

fn push_logs(
    lines: &mut Vec<Line<'static>>,
    report: &DiagnosticsReport,
    filter: &str,
    width: usize,
    palette: &ThemePalette,
) {
    let matching: Vec<&DiagnosticLogEntry> = report.logs_matching(filter).collect();
    let mut extra = if filter.is_empty() {
        format!("  {} shown", report.logs.len())
    } else {
        format!("  {} of {} match", matching.len(), report.logs.len())
    };
    if report.logs_omitted > 0 {
        let _ = write!(extra, ", {} older omitted", report.logs_omitted);
    }
    if report.daemon.is_none() {
        extra.clear();
    }
    section_title(lines, "Baro logs", &extra, width, palette);
    if report.daemon.is_none() {
        let text = "Logs are only available when the daemon answers diagnostics";
        muted_lines(lines, text, width, palette.text_secondary);
        return;
    }
    if matching.is_empty() {
        let text = if filter.is_empty() {
            String::from("No log entries")
        } else {
            format!("No log entries match \"{filter}\"")
        };
        muted_lines(lines, &text, width, palette.text_secondary);
        return;
    }
    let wide = width >= WIDE_MIN_COLS;
    let text_style = Style::default().fg(palette.text_primary);
    for entry in matching {
        let age = report.log_age_label(entry);
        let (age, level, category) = if wide {
            (
                format!(" {age:>9}  "),
                format!("{:<8} ", entry.level.label()),
                format!("{:<10} ", entry.category.label()),
            )
        } else {
            (
                format!(" {age:>8} "),
                format!("{:<8}", entry.level.label()),
                String::new(),
            )
        };
        let prefix = vec![
            Span::styled(age, Style::default().fg(palette.text_secondary)),
            Span::styled(
                level,
                Style::default().fg(level_color(entry.level, palette)),
            ),
            Span::styled(category, Style::default().fg(palette.text_secondary)),
        ];
        prefixed_rows(lines, prefix, &entry.message, text_style, width);
    }
}

#[cfg(test)]
mod tests {
    use baro_core::collector::Collector;
    use baro_core::diagnostics::{DemoDiagnosticsScenario, TargetKind, demo_report};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::SystemSnapshot;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::theme::ThemeKind;

    fn snapshot() -> SystemSnapshot {
        SimCollector::with_scenario(7, SimScenario::MlDataloader)
            .collect()
            .expect("sim snapshot")
    }

    fn report(scenario: DemoDiagnosticsScenario, label: &str) -> DiagnosticsReport {
        demo_report(scenario, label, TargetKind::Remote, &snapshot())
    }

    fn press(state: &mut DiagnosticsUiState, code: KeyCode) -> DiagnosticsKeyOutcome {
        state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn render(state: &DiagnosticsUiState, width: u16, height: u16) -> String {
        let palette = ThemePalette::from_kind(ThemeKind::Dark);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| render_diagnostics(frame, frame.area(), state, &palette))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buf.cell((x, y)).map_or(" ", |c| c.symbol()));
            }
            out.push('\n');
        }
        out
    }

    fn assert_borderless(rendered: &str) {
        for corner in ['┌', '┐', '└', '┘', '╭', '╮', '╰', '╯', '│'] {
            assert!(
                !rendered.contains(corner),
                "found '{corner}' in:\n{rendered}"
            );
        }
    }

    fn degraded_state(focus: DiagnosticsFocus) -> DiagnosticsUiState {
        let mut state = DiagnosticsUiState::default();
        state.open("mbp-m4", DiagnosticsOrigin::Dashboard, focus);
        state.show_report(report(DemoDiagnosticsScenario::Degraded, "mbp-m4"));
        state
    }

    #[test]
    fn live_answers_apply_once_and_superseded_answers_drop() {
        let mut state = DiagnosticsUiState::default();
        state.open(
            "lab",
            DiagnosticsOrigin::HostSwitcher,
            DiagnosticsFocus::Overview,
        );
        let request = |label: &str| DiagnoseRequest {
            target: barod::diagnostics::DiagnosticsTarget::Host(label.to_owned()),
            max_log_entries: 8,
            dial_inactive: false,
            cached_snapshot: None,
        };
        state.request_live(request("lab"), HostRegistry::default());
        assert!(state.is_loading());
        let first = state.take_job().expect("queued job");
        assert!(state.take_job().is_none(), "jobs are handed over once");

        state.request_live(request("lab"), HostRegistry::default());
        let second = state.take_job().expect("refresh job");
        let superseded = DiagnosticsResult {
            generation: first.generation,
            outcome: Ok(report(DemoDiagnosticsScenario::Healthy, "lab")),
        };
        assert!(
            !state.apply_result(superseded),
            "superseded answer must drop"
        );
        assert!(state.is_loading());

        let fresh = DiagnosticsResult {
            generation: second.generation,
            outcome: Ok(report(DemoDiagnosticsScenario::Healthy, "lab")),
        };
        assert!(state.apply_result(fresh.clone()));
        assert!(!state.is_loading());
        assert!(state.report().is_some());
        assert!(!state.apply_result(fresh), "an answer applies only once");

        state.request_live(request("lab"), HostRegistry::default());
        let failed = state.take_job().expect("third job");
        let err = DiagnosticsResult {
            generation: failed.generation,
            outcome: Err(String::from("unknown host")),
        };
        assert!(state.apply_result(err));
        assert_eq!(state.error(), Some("unknown host"));
        assert!(
            state.report().is_some(),
            "a failed refresh keeps the last report"
        );
        assert_eq!(state.origin(), DiagnosticsOrigin::HostSwitcher);
    }

    #[test]
    fn keys_close_quit_refresh_and_edit_the_log_filter() {
        let mut state = degraded_state(DiagnosticsFocus::Overview);
        assert_eq!(
            press(&mut state, KeyCode::Char('r')),
            DiagnosticsKeyOutcome::Refresh
        );
        assert_eq!(
            press(&mut state, KeyCode::Char('q')),
            DiagnosticsKeyOutcome::Quit
        );

        assert_eq!(
            press(&mut state, KeyCode::Char('/')),
            DiagnosticsKeyOutcome::Redraw
        );
        assert!(state.is_editing_filter());
        for ch in "collector".chars() {
            press(&mut state, KeyCode::Char(ch));
        }
        // `q` and `r` are text while the filter is being edited.
        press(&mut state, KeyCode::Char('q'));
        press(&mut state, KeyCode::Backspace);
        assert_eq!(state.filter(), "collector");
        press(&mut state, KeyCode::Enter);
        assert!(!state.is_editing_filter());
        assert_eq!(state.filter(), "collector");

        // Esc clears an applied filter first, then closes.
        assert_eq!(
            press(&mut state, KeyCode::Esc),
            DiagnosticsKeyOutcome::Redraw
        );
        assert_eq!(state.filter(), "");
        assert_eq!(
            press(&mut state, KeyCode::Esc),
            DiagnosticsKeyOutcome::Close
        );

        press(&mut state, KeyCode::Char('/'));
        press(&mut state, KeyCode::Char('x'));
        assert_eq!(
            press(&mut state, KeyCode::Esc),
            DiagnosticsKeyOutcome::Redraw
        );
        assert!(!state.is_editing_filter());
        assert_eq!(state.filter(), "", "Esc while editing clears the filter");

        press(&mut state, KeyCode::Char('/'));
        for _ in 0..(MAX_FILTER_CHARS + 10) {
            press(&mut state, KeyCode::Char('a'));
        }
        assert_eq!(state.filter().chars().count(), MAX_FILTER_CHARS);
    }

    #[test]
    fn log_filter_narrows_rendered_entries_and_reports_no_match() {
        let mut state = degraded_state(DiagnosticsFocus::Overview);
        let total = state.report().map_or(0, |r| r.logs.len());
        assert!(total > 1, "demo report carries several log entries");
        let needle = state
            .report()
            .and_then(|r| r.logs.first())
            .map(|e| e.category.label().to_owned())
            .expect("first log entry");
        state.filter = needle.clone();
        let expected = state
            .report()
            .map_or(0, |r| r.logs_matching(&needle).count());
        let rendered = render(&state, 110, 80);
        assert!(
            rendered.contains(&format!("{expected} of {total} match")),
            "{rendered}"
        );

        state.filter = String::from("zz-no-such-entry");
        let rendered = render(&state, 110, 80);
        assert!(
            rendered.contains("No log entries match \"zz-no-such-entry\""),
            "{rendered}"
        );
    }

    #[test]
    fn scrolling_is_bounded_by_the_rendered_document() {
        let state = degraded_state(DiagnosticsFocus::Overview);
        let mut state = state;
        let _ = render(&state, 58, 24);
        assert_eq!(
            press(&mut state, KeyCode::Up),
            DiagnosticsKeyOutcome::Ignore
        );
        assert_eq!(
            press(&mut state, KeyCode::Char('j')),
            DiagnosticsKeyOutcome::Redraw
        );
        assert_eq!(state.scroll(), 1);
        press(&mut state, KeyCode::Char('G'));
        let max = state.scroll();
        assert!(max > 1, "58x24 must need scrolling");
        assert_eq!(
            press(&mut state, KeyCode::PageDown),
            DiagnosticsKeyOutcome::Ignore
        );
        assert_eq!(state.scroll(), max);
        press(&mut state, KeyCode::PageUp);
        assert!(state.scroll() < max);
        press(&mut state, KeyCode::Char('g'));
        assert_eq!(state.scroll(), 0);

        // A taller terminal shrinks the bound on the next render.
        press(&mut state, KeyCode::End);
        let _ = render(&state, 58, 200);
        assert_eq!(state.scroll(), 0);
    }

    #[test]
    fn opening_from_a_reading_focuses_the_missing_metric_and_keeps_it_on_refresh() {
        let mut state = degraded_state(DiagnosticsFocus::MissingMetric);
        let focused = state
            .focused_metric()
            .expect("degraded demo misses a metric");
        let diagnosis = state
            .report()
            .and_then(|r| r.metric(focused))
            .expect("focused metric is in the report");
        assert_eq!(
            diagnosis.status,
            MetricDiagnosticStatus::InsufficientPermissions
        );

        let rendered = render(&state, 58, 24);
        assert!(
            rendered.contains(&format!("›{}", focused.label())),
            "{rendered}"
        );
        assert!(state.scroll() > 0, "view scrolls to the focused metric");

        state.show_report(report(DemoDiagnosticsScenario::Healthy, "mbp-m4"));
        assert_eq!(
            state.focused_metric(),
            Some(focused),
            "refresh never moves focus"
        );

        let overview = degraded_state(DiagnosticsFocus::Overview);
        assert_eq!(overview.focused_metric(), None);
    }

    #[test]
    fn wide_render_shows_shared_facts_without_boxes() {
        let state = degraded_state(DiagnosticsFocus::Overview);
        let rendered = render(&state, 110, 80);
        assert_borderless(&rendered);
        for label in [
            "Diagnostics",
            "host: mbp-m4",
            "Service health",
            "Status",
            "Degraded",
            "Version",
            "Last sample",
            "Collector errors",
            "Missing permissions",
            "Access",
            "Metrics",
            "Insufficient permissions",
            "Recovery",
            "Grant sensor read access",
            "Baro logs",
            "[/] Filter logs",
            "─",
        ] {
            assert!(
                rendered.contains(label),
                "missing {label:?} in:\n{rendered}"
            );
        }
    }

    #[test]
    fn narrow_render_fits_58_columns_and_shows_loading_calmly() {
        let state = degraded_state(DiagnosticsFocus::Overview);
        let rendered = render(&state, 58, 24);
        assert_borderless(&rendered);
        for label in ["Diagnostics", "Service health", "Status", "[Esc]"] {
            assert!(
                rendered.contains(label),
                "missing {label:?} in:\n{rendered}"
            );
        }

        let mut loading = DiagnosticsUiState::default();
        loading.open(
            "lab",
            DiagnosticsOrigin::Dashboard,
            DiagnosticsFocus::Overview,
        );
        loading.request_live(
            DiagnoseRequest {
                target: barod::diagnostics::DiagnosticsTarget::Host(String::from("lab")),
                max_log_entries: 8,
                dial_inactive: false,
                cached_snapshot: None,
            },
            HostRegistry::default(),
        );
        let rendered = render(&loading, 58, 24);
        assert_borderless(&rendered);
        assert!(rendered.contains("checking…"), "{rendered}");
        assert!(rendered.contains("Checking lab…"), "{rendered}");
        assert!(rendered.contains("Waiting for the report"), "{rendered}");

        for (w, h) in [(1, 1), (20, 3), (30, 8), (58, 6)] {
            assert_borderless(&render(&state, w, h));
        }
    }

    #[test]
    fn offline_reports_explain_missing_logs() {
        let mut state = DiagnosticsUiState::default();
        state.open(
            "lab",
            DiagnosticsOrigin::Dashboard,
            DiagnosticsFocus::Overview,
        );
        state.show_report(report(DemoDiagnosticsScenario::Disconnected, "lab"));
        let rendered = render(&state, 110, 60);
        assert!(rendered.contains("Unreachable"), "{rendered}");
        assert!(
            rendered.contains("Logs are only available when the daemon answers diagnostics"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Check the remote connection"),
            "{rendered}"
        );
        let hints: Vec<String> = state.report().map_or_default(|r| {
            r.recovery
                .iter()
                .filter_map(|s| s.cli_hint.clone())
                .collect()
        });
        assert!(!hints.is_empty(), "the shared report carries a CLI hint");
        for hint in hints {
            assert!(
                !rendered.contains(&hint),
                "no CLI commands in the TUI:\n{rendered}"
            );
        }
    }

    #[test]
    fn app_opens_diagnostics_from_host_switcher_and_inspector_in_demo_mode() {
        use baro_core::diagnostics::DiagnosticsVerdict;
        use baro_core::hosts::PeerStatus;
        use baro_core::types::HostId;

        use crate::app::{AppState, InputMode};
        use crate::ui;

        let ml_snap = SimCollector::with_scenario(7, SimScenario::MlDataloader)
            .collect()
            .expect("ml snap");
        let mbp_snap = SimCollector::with_scenario(11, SimScenario::AgentsMemory)
            .collect()
            .expect("mbp snap");
        let mut app = AppState::with_peers(
            vec![
                (
                    HostId::new("linux-ml").expect("id"),
                    PeerStatus::Connected {
                        transport: String::from("ts"),
                        rtt_ms: Some(4),
                    },
                ),
                (HostId::new("mbp-m4").expect("id"), PeerStatus::Local),
            ],
            0,
            ThemePalette::from_kind(ThemeKind::Dark),
        )
        .with_demo_mode(true);
        app.push_peer_backfill(0, vec![ml_snap]);
        app.push_peer_backfill(1, vec![mbp_snap]);

        let send = |app: &mut AppState, code: KeyCode| {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
        };
        let render_app = |app: &AppState, width: u16, height: u16| -> String {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
            terminal.draw(|frame| ui::render(frame, app)).expect("draw");
            let buf = terminal.backend().buffer();
            let mut out = String::new();
            for y in 0..height {
                for x in 0..width {
                    out.push_str(buf.cell((x, y)).map_or(" ", |c| c.symbol()));
                }
                out.push('\n');
            }
            out
        };

        // Host switcher -> `d` on highlighted `mbp-m4` opens overview and Esc returns to switcher.
        send(&mut app, KeyCode::Char('h'));
        send(&mut app, KeyCode::Char('j'));
        send(&mut app, KeyCode::Char('d'));
        assert_eq!(app.input_mode, InputMode::Diagnostics);
        assert_eq!(app.active_modal_name(), Some("diagnostics"));
        assert_eq!(app.diagnostics.host_label(), "mbp-m4");
        assert_eq!(
            app.diagnostics.report().map(|r| r.verdict),
            Some(DiagnosticsVerdict::Degraded)
        );
        assert_eq!(app.diagnostics.focused_metric(), None);
        send(&mut app, KeyCode::Esc);
        assert_eq!(app.input_mode, InputMode::HostSwitcher);

        // Switch to `mbp-m4`, open inspector, press `d` -> focuses missing metric (`CPU power`).
        send(&mut app, KeyCode::Enter);
        assert_eq!(app.active_host_label(), Some("mbp-m4"));
        send(&mut app, KeyCode::Enter);
        assert!(app.inspector_open);
        let insp = render_app(&app, 110, 32);
        assert!(insp.contains("[d] Diagnose"), "{insp}");
        send(&mut app, KeyCode::Char('d'));
        assert_eq!(app.input_mode, InputMode::Diagnostics);
        assert_eq!(app.diagnostics.focused_metric(), Some(MetricId::CpuPower));
        let wide = render_app(&app, 110, 32);
        assert_borderless(&wide);
        assert!(wide.contains("Service health"), "{wide}");
        assert!(wide.contains("›CPU power"), "{wide}");
        send(&mut app, KeyCode::Esc);
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.inspector_open);

        // Reopening directly in a narrow 58x24 split scrolls straight to the missing metric.
        send(&mut app, KeyCode::Char('d'));
        let narrow = render_app(&app, 58, 24);
        assert_borderless(&narrow);
        assert!(narrow.contains("›CPU power"), "{narrow}");
        send(&mut app, KeyCode::Esc);
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.inspector_open);

        // Help documents diagnostics shortcuts.
        send(&mut app, KeyCode::Char('?'));
        let help = render_app(&app, 110, 32);
        assert!(help.contains("d / h -> d"), "{help}");
        assert!(help.contains("Diagnose"), "{help}");
    }

    #[test]
    fn app_queues_live_diagnostics_job_with_cached_snapshot() {
        use crate::app::{AppState, InputMode};

        let mut app = AppState::new(ThemeKind::Dark);
        app.push_snapshot(snapshot());
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::Diagnostics);
        assert!(app.diagnostics.is_loading());
        assert!(app.has_pending_background_work());
        let job = app.diagnostics.take_job().expect("live diagnose job");
        assert!(!job.request.dial_inactive);
        assert!(job.request.cached_snapshot.is_some());
        assert!(!job.cancel.load(Ordering::Acquire));

        // Closing diagnostics cancels the active job and stops background loading.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(!app.diagnostics.is_loading());
        assert!(!app.has_pending_background_work());
        assert!(job.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn adhoc_ip_labels_are_redacted_while_loading_and_offline_provenance_is_visible() {
        let mut state = DiagnosticsUiState::default();
        state.open(
            "10.0.0.5:47621",
            DiagnosticsOrigin::Dashboard,
            DiagnosticsFocus::Overview,
        );
        state.request_live(
            DiagnoseRequest {
                target: barod::diagnostics::DiagnosticsTarget::Local { socket: None },
                max_log_entries: 8,
                dial_inactive: false,
                cached_snapshot: None,
            },
            HostRegistry::default(),
        );
        let loading_screen = render(&state, 110, 24);
        assert!(!loading_screen.contains("10.0.0.5"), "{loading_screen}");
        assert!(loading_screen.contains("redacted-host"), "{loading_screen}");

        // Offline report visibly displays observation timestamp and client source.
        state.show_report(demo_report(
            DemoDiagnosticsScenario::Disconnected,
            "lab",
            TargetKind::Remote,
            &snapshot(),
        ));
        let offline_screen = render(&state, 110, 32);
        assert!(offline_screen.contains("Observed"), "{offline_screen}");
        assert!(
            offline_screen.contains("observed by this client"),
            "{offline_screen}"
        );
        assert!(offline_screen.contains("UTC"), "{offline_screen}");
    }

    #[test]
    fn tui_diagnostics_respects_inactive_saved_host_named_local_and_redacts_adhoc_peers() {
        use baro_core::hosts::{Endpoint, HostEntry, PeerOrigin, PeerStatus};
        use baro_core::types::HostId;
        use barod::client::{LivePeerPlan, PeerSpec};
        use barod::diagnostics::{DiagnosticsTarget, diagnose};

        use crate::app::{AppState, InputMode};

        // 1. Saved inactive host named `Local` routes through `DiagnosticsTarget::Host("Local")`
        //    so `diagnose` honors `inactive_hosts` instead of attempting a connection.
        let mut reg = HostRegistry::default();
        let tcp_ep = Endpoint::parse("tcp://192.0.2.1:47621").expect("tcp ep");
        let local_id = HostId::new("Local").expect("Local");
        reg.upsert(HostEntry {
            label: local_id.clone(),
            endpoints: vec![tcp_ep.clone()],
            icon: None,
        });
        let _ = reg.inactive_hosts.insert(String::from("Local"));

        let local_plan = LivePeerPlan {
            specs: vec![PeerSpec::Remote {
                label: local_id.clone(),
                endpoints: vec![tcp_ep],
            }],
            initial_slots: vec![(
                local_id.clone(),
                PeerStatus::Reconnecting { last_error: None },
            )],
            origins: vec![PeerOrigin::Registry { key: local_id }],
            active_idx: 0,
        };
        let mut app = AppState::with_peers(
            local_plan.initial_slots.clone(),
            local_plan.active_idx,
            ThemePalette::from_kind(ThemeKind::Dark),
        )
        .with_plan_metadata(&local_plan);
        app.host_manager.registry = reg;

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::Diagnostics);
        let job = app.diagnostics.take_job().expect("live job for Local");
        assert_eq!(
            job.request.target,
            DiagnosticsTarget::Host(String::from("Local"))
        );
        let report = diagnose(&job.request, &job.registry).expect("inactive report");
        assert_eq!(
            report.client.connection,
            baro_core::diagnostics::ConnectionState::InactiveHost
        );
        assert!(report.daemon.is_none());

        // 2. Ad-hoc CLI URIs (`ssh://buildrunner`, `pair://<eid>`) never expose derived labels.
        let ssh_ep = Endpoint::parse("ssh://buildrunner").expect("ssh ep");
        let pair_ep = Endpoint::parse(
            "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .expect("pair ep");
        for (slot_label, ep, expected_display, secret) in [
            ("buildrunner", ssh_ep, "ssh-host", "buildrunner"),
            ("pair-0123456789", pair_ep, "paired-host", "0123456789"),
        ] {
            let slot_id = HostId::new(slot_label).expect("label");
            let plan = LivePeerPlan {
                specs: vec![PeerSpec::Remote {
                    label: slot_id.clone(),
                    endpoints: vec![ep.clone()],
                }],
                initial_slots: vec![(slot_id, PeerStatus::Connecting)],
                origins: vec![PeerOrigin::CliAdHoc {
                    endpoints: vec![ep],
                }],
                active_idx: 0,
            };
            let mut adhoc_app = AppState::with_peers(
                plan.initial_slots.clone(),
                plan.active_idx,
                ThemePalette::from_kind(ThemeKind::Dark),
            )
            .with_plan_metadata(&plan);
            adhoc_app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
            assert_eq!(adhoc_app.diagnostics.display_host_label(), expected_display);
            let loading = render(&adhoc_app.diagnostics, 110, 24);
            assert!(
                !loading.contains(secret),
                "loading leaked {secret}: {loading}"
            );
            let job = adhoc_app.diagnostics.take_job().expect("adhoc job");
            assert!(
                matches!(
                    job.request.target,
                    DiagnosticsTarget::Endpoints { ref label, .. } if label == expected_display
                ),
                "unexpected ad-hoc target: {:?}",
                job.request.target
            );
        }
    }
}
