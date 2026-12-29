//! Native read-only host diagnostics drawer: service health, per-metric availability, recovery
//! guidance and bounded redacted Baro logs, built from the shared `baro.diagnostics.v1` report.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use baro_core::diagnostics::{
    ConnectionState, DEFAULT_DIAGNOSTIC_LOG_ENTRIES, DaemonCapability, DemoDiagnosticsScenario,
    DiagnosticLogEntry, DiagnosticTone, DiagnosticsReport, DiagnosticsVerdict, FactSource,
    LogLevel, MetricDiagnosis, MetricId, RecoveryGuidance, TargetKind, demo_report,
    redact_diagnostic_text, safe_target_label,
};
use baro_core::hosts::{Endpoint, HostRegistry, PeerOrigin};
use baro_core::profiles::Metric;
use baro_core::types::SystemSnapshot;
use barod::diagnostics::{
    DiagnoseRequest, DiagnosticsCancelSlot, DiagnosticsTarget, diagnose_cancellable,
};
use gpui::{
    Context, Div, Hsla, MouseButton, ScrollHandle, SharedString, Stateful, div, point, prelude::*,
    px,
};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{
    BaroGuiView, LiveStatusRegion, MONO_FONT, scroll_overflow_indicator, tabular_features,
    toolbar_btn,
};

/// Longest log filter accepted, keeping the field and matching bounded.
const MAX_FILTER_CHARS: usize = 64;

/// Keyboard-focusable controls in tab order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticsControl {
    Filter,
    Refresh,
    Close,
}

impl DiagnosticsControl {
    const ORDER: [Self; 3] = [Self::Filter, Self::Refresh, Self::Close];

    fn index(self) -> usize {
        Self::ORDER.iter().position(|c| *c == self).unwrap_or(0)
    }
}

/// What the view must do after the drawer handled an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticsOutcome {
    Ignored,
    Changed,
    Refresh,
    Close,
}

/// Host the drawer diagnoses, keyed by its stable origin so refreshes survive reorders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticsSubject {
    pub(crate) label: String,
    pub(crate) origin: PeerOrigin,
    pub(crate) endpoint_fingerprint: Option<String>,
}

/// Where closing the diagnostics drawer should return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DiagnosticsReturnTarget {
    #[default]
    Dashboard,
    FleetOverview,
}

/// Drawer state. The last report stays visible while a refresh runs so the layout never jumps.
pub(crate) struct DiagnosticsModal {
    pub(crate) open: bool,
    return_target: DiagnosticsReturnTarget,
    subject: Option<DiagnosticsSubject>,
    focus_metric: Option<MetricId>,
    filter: String,
    report: Option<DiagnosticsReport>,
    loading: bool,
    error: Option<String>,
    generation: u64,
    cancel_slot: DiagnosticsCancelSlot,
    focus: DiagnosticsControl,
    pub(crate) status_epoch: u64,
    pub(crate) scroll: ScrollHandle,
}

impl std::fmt::Debug for DiagnosticsModal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticsModal")
            .field("open", &self.open)
            .field("subject", &self.subject)
            .field("loading", &self.loading)
            .field("focus", &self.focus)
            .finish_non_exhaustive()
    }
}

impl DiagnosticsModal {
    pub(crate) fn new() -> Self {
        Self {
            open: false,
            return_target: DiagnosticsReturnTarget::Dashboard,
            subject: None,
            focus_metric: None,
            filter: String::new(),
            report: None,
            loading: false,
            error: None,
            generation: 0,
            cancel_slot: DiagnosticsCancelSlot::default(),
            focus: DiagnosticsControl::Filter,
            status_epoch: 0,
            scroll: ScrollHandle::new(),
        }
    }

    /// Opens the drawer for `subject` and starts a run; cancels any prior run and returns its
    /// generation and cancellation handle.
    pub(crate) fn open(
        &mut self,
        subject: DiagnosticsSubject,
        focus_metric: Option<MetricId>,
    ) -> (u64, Arc<AtomicBool>) {
        self.cancel_slot.cancel();
        if self.subject.as_ref() != Some(&subject) {
            self.report = None;
            self.filter.clear();
        }
        self.subject = Some(subject);
        self.focus_metric = focus_metric;
        self.return_target = DiagnosticsReturnTarget::Dashboard;
        self.open = true;
        self.focus = DiagnosticsControl::Filter;
        self.scroll = ScrollHandle::new();
        self.start_run()
    }

    /// Starts a refresh run, coalescing redundant triggers while a live fetch is already running.
    pub(crate) fn begin_refresh(&mut self) -> Option<(u64, Arc<AtomicBool>)> {
        if self.loading {
            return None;
        }
        Some(self.start_run())
    }

    fn start_run(&mut self) -> (u64, Arc<AtomicBool>) {
        let cancel = self.cancel_slot.arm();
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.error = None;
        self.status_epoch = self.status_epoch.wrapping_add(1);
        (self.generation, cancel)
    }

    /// Applies a finished run. Stale generations and results after close are dropped.
    pub(crate) fn finish(
        &mut self,
        generation: u64,
        result: Result<DiagnosticsReport, String>,
    ) -> bool {
        if !self.open || generation != self.generation {
            return false;
        }
        self.loading = false;
        self.cancel_slot.clear();
        self.status_epoch = self.status_epoch.wrapping_add(1);
        match result {
            Ok(report) => {
                self.report = Some(report);
                self.error = None;
            }
            Err(err) => self.error = Some(redact_diagnostic_text(&err)),
        }
        true
    }

    /// Records where closing the drawer should return.
    pub(crate) fn set_return_target(&mut self, target: DiagnosticsReturnTarget) {
        self.return_target = target;
    }

    /// Closes the drawer, cancels any run in flight, and resets the return target.
    pub(crate) fn close(&mut self) {
        self.cancel_slot.cancel();
        self.open = false;
        self.return_target = DiagnosticsReturnTarget::Dashboard;
        self.loading = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Closes the drawer like [`Self::close`] and returns where the view should return.
    pub(crate) fn close_returning(&mut self) -> DiagnosticsReturnTarget {
        let target = self.return_target;
        self.close();
        target
    }

    /// Redacted host label safe for every header, subtitle, and loading message.
    pub(crate) fn display_host_label(&self) -> String {
        self.report.as_ref().map_or_else(
            || {
                self.subject.as_ref().map_or_else(
                    || String::from("this host"),
                    |s| safe_target_label(&s.label),
                )
            },
            |r| r.client.target_label.clone(),
        )
    }

    pub(crate) const fn subject(&self) -> Option<&DiagnosticsSubject> {
        self.subject.as_ref()
    }

    pub(crate) const fn report(&self) -> Option<&DiagnosticsReport> {
        self.report.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn filter(&self) -> &str {
        &self.filter
    }

    pub(crate) const fn focused(&self) -> DiagnosticsControl {
        self.focus
    }

    /// Metric rows in report order, with the metric the drawer was opened from first.
    pub(crate) fn metric_rows(&self) -> Vec<&MetricDiagnosis> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        let focused = self.focus_metric;
        let mut rows: Vec<&MetricDiagnosis> = report
            .metrics
            .iter()
            .filter(|m| Some(m.metric) == focused)
            .collect();
        rows.extend(report.metrics.iter().filter(|m| Some(m.metric) != focused));
        rows
    }

    /// Log entries matching the current filter (case-insensitive; empty shows all).
    pub(crate) fn visible_logs(&self) -> Vec<&DiagnosticLogEntry> {
        self.report
            .as_ref()
            .map_or_default(|r| r.logs_matching(&self.filter).collect())
    }

    /// Live status text and tone for the strip under the header.
    pub(crate) fn status_line(&self) -> (String, DiagnosticTone) {
        let host = self.display_host_label();
        if let Some(err) = &self.error {
            return (format!("Diagnostics failed: {err}"), DiagnosticTone::Error);
        }
        match (&self.report, self.loading) {
            (None, _) => (
                format!("Collecting read-only facts from {host}…"),
                DiagnosticTone::Muted,
            ),
            (Some(_), true) => (format!("Refreshing {host}…"), DiagnosticTone::Muted),
            (Some(report), false) => (report_status_summary(report), report.verdict.tone()),
        }
    }

    fn move_focus(&mut self, forward: bool) {
        let len = DiagnosticsControl::ORDER.len();
        let idx = self.focus.index();
        let next = if forward {
            (idx + 1) % len
        } else {
            (idx + len - 1) % len
        };
        self.focus = DiagnosticsControl::ORDER
            .get(next)
            .copied()
            .unwrap_or(DiagnosticsControl::Filter);
    }

    fn push_filter(&mut self, text: &str) {
        let room = MAX_FILTER_CHARS.saturating_sub(self.filter.chars().count());
        self.filter
            .extend(text.chars().filter(|c| !c.is_control()).take(room));
        self.scroll_to_logs();
    }

    fn scroll_to_logs(&self) {
        self.scroll
            .set_offset(point(px(0.0), -self.scroll.max_offset().y));
    }

    fn scroll_by(&self, delta_px: f32) {
        crate::backup_modal::scroll_handle_by(&self.scroll, delta_px);
    }

    /// Handles one key press. `key` uses GPUI key names (`tab`, `enter`, `space`, …).
    pub(crate) fn handle_key(
        &mut self,
        key: &str,
        shift: bool,
        command: bool,
        typed: Option<&str>,
    ) -> DiagnosticsOutcome {
        let on_filter = self.focus == DiagnosticsControl::Filter;
        match key {
            "escape" => return DiagnosticsOutcome::Close,
            "tab" => self.move_focus(!shift),
            "up" => self.scroll_by(-48.0),
            "down" => self.scroll_by(48.0),
            "pageup" => self.scroll_by(-240.0),
            "pagedown" => self.scroll_by(240.0),
            "r" if command => return DiagnosticsOutcome::Refresh,
            "j" if !on_filter && !command => self.scroll_by(48.0),
            "k" if !on_filter && !command => self.scroll_by(-48.0),
            "enter" | "space" if !on_filter => return self.activate(self.focus),
            "enter" => return DiagnosticsOutcome::Ignored,
            "backspace" if on_filter => {
                if self.filter.pop().is_none() {
                    return DiagnosticsOutcome::Ignored;
                }
                self.scroll_to_logs();
            }
            "u" if on_filter && command => {
                self.filter.clear();
                self.scroll_to_logs();
            }
            _ if command || !on_filter => return DiagnosticsOutcome::Ignored,
            "space" => self.push_filter(" "),
            _ => match typed {
                Some(text) if !text.chars().any(char::is_control) => self.push_filter(text),
                _ => return DiagnosticsOutcome::Ignored,
            },
        }
        DiagnosticsOutcome::Changed
    }

    /// Inserts the first pasted line into the log filter.
    pub(crate) fn paste(&mut self, text: &str) {
        self.focus = DiagnosticsControl::Filter;
        self.push_filter(text.lines().next().unwrap_or_default());
    }

    /// Focuses and operates a control, as a click, Enter or Space does.
    pub(crate) fn activate(&mut self, control: DiagnosticsControl) -> DiagnosticsOutcome {
        self.focus = control;
        match control {
            DiagnosticsControl::Filter => {
                self.scroll_to_logs();
                DiagnosticsOutcome::Changed
            }
            DiagnosticsControl::Refresh => DiagnosticsOutcome::Refresh,
            DiagnosticsControl::Close => DiagnosticsOutcome::Close,
        }
    }
}

/// Facts about the chosen host needed to plan a diagnostics run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiagnosticsContext<'a> {
    pub(crate) label: &'a str,
    pub(crate) origin: &'a PeerOrigin,
    pub(crate) is_local: bool,
    pub(crate) endpoints: &'a [Endpoint],
    pub(crate) snapshot: Option<&'a SystemSnapshot>,
    pub(crate) demo: bool,
    pub(crate) registry: &'a HostRegistry,
}

/// How a run produces its report: demo builds it at once; live work runs off the UI thread.
#[derive(Debug)]
pub(crate) enum DiagnosticsJob {
    Ready(Result<Box<DiagnosticsReport>, String>),
    Live(Box<DiagnoseRequest>, HostRegistry),
}

/// Plans a run. Demo sessions never touch the network and reuse the host's cached sample.
pub(crate) fn plan_diagnostics_job(ctx: &DiagnosticsContext<'_>) -> DiagnosticsJob {
    if ctx.demo {
        return DiagnosticsJob::Ready(
            ctx.snapshot
                .map(|snap| Box::new(demo_diagnostics_report(ctx.label, ctx.is_local, snap)))
                .ok_or_else(|| {
                    String::from("No sample yet. Wait for the first reading, then refresh.")
                }),
        );
    }
    DiagnosticsJob::Live(
        Box::new(DiagnoseRequest {
            target: diagnostics_target(ctx.origin, ctx.label, ctx.endpoints),
            max_log_entries: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
            dial_inactive: false,
            cached_snapshot: ctx.snapshot.cloned(),
        }),
        ctx.registry.clone(),
    )
}

/// Runs a live diagnostics pass; stops early if `cancel` becomes `true`.
pub(crate) fn run_diagnostics_job(
    request: &DiagnoseRequest,
    registry: &HostRegistry,
    cancel: &AtomicBool,
) -> Result<DiagnosticsReport, String> {
    diagnose_cancellable(request, registry, Some(cancel)).map_err(|err| err.to_string())
}

fn report_status_summary(report: &DiagnosticsReport) -> String {
    match report.verdict {
        DiagnosticsVerdict::Healthy => String::from("Healthy · every expected reading is arriving"),
        DiagnosticsVerdict::Denied => format!(
            "{} · no host details were shared",
            report.client.connection.label()
        ),
        DiagnosticsVerdict::Unreachable => String::from("Unreachable · daemon did not answer"),
        DiagnosticsVerdict::Degraded => {
            let missing = report.missing_metrics().count();
            if report.client.connection == ConnectionState::InactiveHost {
                String::from("Degraded · restored host is inactive and was not contacted")
            } else if missing > 0 {
                format!(
                    "Degraded · {missing} of {} readings need attention",
                    report.metrics.len()
                )
            } else if report.client.daemon_capability == DaemonCapability::LegacyUnsupported {
                String::from("Degraded · daemon predates diagnostics")
            } else {
                String::from("Degraded · check service health and logs")
            }
        }
    }
}

/// Deterministic demo report for a simulated host (`mbp-m4` degraded, others healthy).
pub(crate) fn demo_diagnostics_report(
    label: &str,
    is_local: bool,
    snap: &SystemSnapshot,
) -> DiagnosticsReport {
    let kind = if is_local {
        TargetKind::Local
    } else {
        TargetKind::Remote
    };
    demo_report(
        DemoDiagnosticsScenario::for_demo_host(label),
        label,
        kind,
        snap,
    )
}

/// Diagnostics target for a configured peer, preferring its saved label or explicit route.
pub(crate) fn diagnostics_target(
    origin: &PeerOrigin,
    label: &str,
    endpoints: &[Endpoint],
) -> DiagnosticsTarget {
    match origin {
        PeerOrigin::Local => match endpoints.first() {
            Some(Endpoint::Unix(path)) => DiagnosticsTarget::Local {
                socket: Some(path.clone()),
            },
            Some(ep @ Endpoint::Tcp { .. }) => DiagnosticsTarget::Tcp(ep.to_string()),
            _ => DiagnosticsTarget::Local { socket: None },
        },
        PeerOrigin::Registry { key } => DiagnosticsTarget::Host(key.as_str().to_owned()),
        PeerOrigin::CliAdHoc { .. } => {
            if endpoints.is_empty() {
                DiagnosticsTarget::Host(label.to_owned())
            } else {
                DiagnosticsTarget::Endpoints {
                    label: barod::diagnostics::redacted_adhoc_target_label(endpoints).to_owned(),
                    endpoints: endpoints.to_vec(),
                }
            }
        }
        PeerOrigin::CliAlias { .. } => {
            if endpoints.is_empty() {
                DiagnosticsTarget::Host(label.to_owned())
            } else {
                DiagnosticsTarget::Endpoints {
                    label: label.to_owned(),
                    endpoints: endpoints.to_vec(),
                }
            }
        }
    }
}

/// Diagnosed metric behind a dashboard reading, when one exists.
pub(crate) const fn metric_for_reading(metric: Metric) -> Option<MetricId> {
    match metric {
        Metric::Frame => Some(MetricId::FramePacing),
        Metric::Cpu => Some(MetricId::CpuUsage),
        Metric::Memory => Some(MetricId::MemoryPressure),
        Metric::Gpu => Some(MetricId::Gpu),
        Metric::Storage => Some(MetricId::StoragePressure),
        Metric::Network => None,
    }
}

/// Unavailable metric to focus when opening diagnostics from a subsystem reading row.
pub(crate) fn unavailable_metric_for_reading(
    snap: &SystemSnapshot,
    metric: Metric,
    primary: &str,
) -> Option<MetricId> {
    if primary == "--" {
        return metric_for_reading(metric);
    }
    match metric {
        Metric::Cpu if snap.cpu.power_w.is_none() => Some(MetricId::CpuPower),
        Metric::Cpu if snap.cpu.temp_c.is_none() => Some(MetricId::CpuTemperature),
        _ => None,
    }
}

/// GUI-safe recovery explanation combining `detail` and affected metrics, never CLI commands.
fn recovery_detail_text(step: &RecoveryGuidance) -> String {
    let affected = step
        .metrics
        .iter()
        .map(|m| m.label())
        .collect::<Vec<_>>()
        .join(", ");
    if affected.is_empty() {
        step.detail.clone()
    } else {
        format!("{} Affects {affected}.", step.detail)
    }
}

fn tone_color(tone: DiagnosticTone, pal: &GuiPalette) -> Hsla {
    match tone {
        DiagnosticTone::Normal => pal.text_primary,
        DiagnosticTone::Muted => pal.text_muted,
        DiagnosticTone::Warning => pal.pressure,
        DiagnosticTone::Error => pal.stall,
    }
}

const fn level_tone(level: LogLevel) -> DiagnosticTone {
    match level {
        LogLevel::Info => DiagnosticTone::Muted,
        LogLevel::Warning => DiagnosticTone::Warning,
        LogLevel::Error => DiagnosticTone::Error,
    }
}

/// Renders the occluding diagnostics drawer.
pub(crate) fn render_diagnostics_modal(
    modal: &DiagnosticsModal,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let host = modal.display_host_label();
    let subtitle = format!("{host} · Read-only, never changes settings, access or services");
    let (status_text, status_tone) = modal.status_line();
    let radius = chrome.control_radius_px;
    div()
        .id("diagnostics-backdrop")
        .debug_selector(|| String::from("baro-diagnostics-backdrop"))
        .absolute()
        .inset_0()
        .occlude()
        .bg(pal.backdrop_scrim)
        .flex()
        .items_start()
        .justify_center()
        .p_4()
        .overflow_hidden()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_diagnostics(cx)),
        )
        .child(
            div()
                .id("diagnostics-dialog")
                .role(gpui::Role::Dialog)
                .aria_label("Diagnostics")
                .aria_description(subtitle.clone())
                .debug_selector(|| String::from("baro-diagnostics-dialog"))
                .w_full()
                .max_w(px(740.0))
                .h(px(660.0))
                .max_h_full()
                .min_h(px(0.0))
                .overflow_hidden()
                .rounded(px(chrome.modal_radius_px))
                .border_1()
                .border_color(pal.border_strong)
                .bg(pal.bg_rail)
                .shadow_lg()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(render_header(modal, subtitle, pal))
                .child(LiveStatusRegion::diagnostics_status(
                    status_text,
                    status_tone,
                    modal.status_epoch,
                    pal,
                ))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(render_body(modal, pal, cx))
                        .child(scroll_overflow_indicator(
                            modal.scroll.clone(),
                            pal.bg_rail,
                            pal,
                            "baro-diagnostics-scroll-cue",
                        )),
                )
                .child(render_footer(modal, pal, radius, cx)),
        )
}

fn render_header(modal: &DiagnosticsModal, subtitle: String, pal: &GuiPalette) -> Div {
    let (verdict, color) = modal.report().map_or_else(
        || (String::from("Checking"), pal.text_muted),
        |r| {
            (
                r.verdict.label().to_owned(),
                tone_color(r.verdict.tone(), pal),
            )
        },
    );
    div()
        .flex_shrink_0()
        .px_3()
        .py_2p5()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .min_w(px(0.0))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(pal.text_primary)
                        .child("Diagnostics"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.text_muted)
                        .truncate()
                        .child(subtitle),
                ),
        )
        .child(
            div()
                .id("diagnostics-verdict")
                .role(gpui::Role::Label)
                .aria_label(format!("Verdict: {verdict}"))
                .aria_value(format!("Verdict: {verdict}"))
                .flex_shrink_0()
                .min_w(px(96.0))
                .flex()
                .justify_end()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(color)
                .child(verdict),
        )
}

fn render_body(
    modal: &DiagnosticsModal,
    pal: &GuiPalette,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let body = div()
        .id("diagnostics-body")
        .role(gpui::Role::Group)
        .aria_label("Diagnostics details")
        .debug_selector(|| String::from("baro-diagnostics-body"))
        .track_scroll(&modal.scroll)
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .px_3()
        .pb_3()
        .flex()
        .flex_col();
    let Some(report) = modal.report() else {
        let text = if modal.error.is_some() {
            "No diagnostics yet. Press Refresh to try again."
        } else {
            "Asking the daemon for service health, sensor access and recent log entries."
        };
        return body.child(muted_line("diagnostics-empty", text, pal).pt_3());
    };
    let mut health = section("diagnostics-health", "Service health", true, pal);
    for (idx, row) in report.health_rows().into_iter().enumerate() {
        health = health.child(fact_row(
            SharedString::from(format!("diagnostics-health-{idx}")),
            row.label,
            &row.value,
            tone_color(row.tone, pal),
            pal,
        ));
    }
    let mut body = body.child(health);
    if !report.recovery.is_empty() {
        body = body.child(render_recovery(report, pal));
    }
    if let Some(note) = &report.capability_note {
        body = body.child(
            section("diagnostics-capability", "Capability", false, pal).child(muted_line(
                "diagnostics-capability-note",
                note,
                pal,
            )),
        );
    }
    body.child(render_metrics(modal, pal))
        .child(render_logs(modal, report, pal, cx))
}

fn render_recovery(report: &DiagnosticsReport, pal: &GuiPalette) -> Stateful<Div> {
    let mut recovery = section("diagnostics-recovery", "What to do next", false, pal);
    for (idx, step) in report.recovery.iter().enumerate() {
        let detail = recovery_detail_text(step);
        let a11y_text = format!("{} · {detail}", step.summary);
        recovery = recovery.child(
            div()
                .id(SharedString::from(format!("diagnostics-recovery-{idx}")))
                .role(gpui::Role::Label)
                .aria_label(a11y_text.clone())
                .aria_value(a11y_text)
                .py_0p5()
                .flex()
                .flex_col()
                .text_xs()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(pal.text_primary)
                        .child(step.summary.clone()),
                )
                .child(div().text_color(pal.text_secondary).child(detail)),
        );
    }
    recovery
}

fn render_metrics(modal: &DiagnosticsModal, pal: &GuiPalette) -> Stateful<Div> {
    let provenance = modal
        .report()
        .and_then(DiagnosticsReport::metrics_provenance_label);
    let mut metrics = div()
        .id("diagnostics-metrics")
        .role(gpui::Role::Group)
        .aria_label("Readings")
        .pt_2()
        .pb_1()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .pb_0p5()
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(pal.text_secondary)
                        .child("Readings"),
                )
                .when_some(provenance, |el, prov| {
                    el.child(muted_line("diagnostics-metrics-provenance", &prov, pal))
                }),
        );
    for row in modal.metric_rows() {
        let focused = Some(row.metric) == modal.focus_metric;
        let label = row.metric.label();
        let status = row.status.label();
        let description = if focused {
            "Opened from this reading"
        } else if row.source == FactSource::ClientLocal {
            row.source.label()
        } else {
            ""
        };
        let a11y_text = format!("{label}: {status} · {}", row.detail);
        metrics = metrics.child(
            div()
                .id(SharedString::from(format!(
                    "diagnostics-metric-{}",
                    row.metric.key()
                )))
                .debug_selector({
                    let key = row.metric.key();
                    move || format!("baro-diagnostics-metric-{key}")
                })
                .role(gpui::Role::Label)
                .aria_label(a11y_text.clone())
                .aria_value(a11y_text)
                .when(!description.is_empty(), |el| {
                    el.aria_description(description)
                })
                .when(focused, |el| el.bg(pal.bg_hover))
                .px_1()
                .py_0p5()
                .rounded(px(4.0))
                .flex()
                .flex_row()
                .items_baseline()
                .gap_3()
                .text_xs()
                .child(
                    div()
                        .w(px(128.0))
                        .flex_shrink_0()
                        .text_color(pal.text_secondary)
                        .child(label),
                )
                .child(
                    div()
                        .w(px(152.0))
                        .flex_shrink_0()
                        .text_color(tone_color(row.status.tone(), pal))
                        .child(status),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(pal.text_muted)
                        .child(row.detail.clone()),
                ),
        );
    }
    metrics
}

fn render_logs(
    modal: &DiagnosticsModal,
    report: &DiagnosticsReport,
    pal: &GuiPalette,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let visible = modal.visible_logs();
    let mut summary = format!(
        "Showing {} of {} redacted entries",
        visible.len(),
        report.logs.len()
    );
    if report.logs_omitted > 0 {
        let _ = write!(summary, " · {} older entries omitted", report.logs_omitted);
    }
    let mut logs = div()
        .id("diagnostics-logs")
        .role(gpui::Role::Group)
        .aria_label("Baro logs")
        .pt_2()
        .pb_1()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .pb_0p5()
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(pal.text_secondary)
                        .child("Baro logs"),
                )
                .child(muted_line("diagnostics-logs-count", &summary, pal)),
        )
        .child(filter_input(modal, pal, cx));
    if visible.is_empty() {
        let text = if report.logs.is_empty() {
            "No log entries from this daemon"
        } else {
            "No log entries match this filter"
        };
        logs = logs.child(muted_line("diagnostics-logs-empty", text, pal));
    }
    for (idx, entry) in visible.iter().enumerate() {
        let age = report.log_age_label(entry);
        let level = entry.level.label();
        let category = entry.category.label();
        let a11y_text = format!("{age} · {level} · {category} · {}", entry.message);
        logs = logs.child(
            div()
                .id(SharedString::from(format!("diagnostics-log-{idx}")))
                .role(gpui::Role::Label)
                .aria_label(a11y_text.clone())
                .aria_value(a11y_text)
                .flex()
                .flex_row()
                .items_baseline()
                .gap_3()
                .font_family(MONO_FONT)
                .text_xs()
                .child(log_cell(age, 72.0, pal.text_muted))
                .child(log_cell(
                    level.to_owned(),
                    64.0,
                    tone_color(level_tone(entry.level), pal),
                ))
                .child(log_cell(category.to_owned(), 80.0, pal.text_muted))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(pal.text_primary)
                        .child(entry.message.clone()),
                ),
        );
    }
    logs
}

fn log_cell(text: String, width_px: f32, color: Hsla) -> Div {
    div()
        .w(px(width_px))
        .flex_shrink_0()
        .whitespace_nowrap()
        .font_features(tabular_features())
        .text_color(color)
        .child(text)
}

fn filter_input(
    modal: &DiagnosticsModal,
    pal: &GuiPalette,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let focused = modal.focused() == DiagnosticsControl::Filter;
    let caret = if focused { "▏" } else { "" };
    let shown = if modal.filter().is_empty() && !focused {
        String::from("Type to filter")
    } else {
        format!("{}{caret}", modal.filter())
    };
    div()
        .id("diagnostics-filter-input")
        .debug_selector(|| String::from("baro-diagnostics-filter"))
        .role(gpui::Role::TextInput)
        .aria_label("Filter logs")
        .aria_value(modal.filter().to_owned())
        .when(
            focused,
            gpui::StatefulInteractiveElement::aria_active_descendant,
        )
        .mb_1()
        .px_1()
        .py(px(3.0))
        .border_b_1()
        .border_color(if focused {
            pal.accent
        } else {
            pal.border_hairline
        })
        .font_family(MONO_FONT)
        .text_xs()
        .text_color(if modal.filter().is_empty() && !focused {
            pal.text_muted
        } else {
            pal.text_primary
        })
        .overflow_hidden()
        .whitespace_nowrap()
        .cursor_text()
        .on_click(cx.listener(|this, _, _, cx| {
            this.activate_diagnostics_control(DiagnosticsControl::Filter, cx);
        }))
        .child(shown)
}

fn render_footer(
    modal: &DiagnosticsModal,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let button = |control: DiagnosticsControl,
                  id: &'static str,
                  label: &'static str,
                  cx: &mut Context<BaroGuiView>| {
        let el = toolbar_btn(
            id,
            label,
            false,
            pal,
            radius,
            cx.listener(move |this, _, _, cx| this.activate_diagnostics_control(control, cx)),
        );
        if modal.focused() == control {
            el.border_color(pal.accent)
                .text_color(pal.text_primary)
                .aria_active_descendant()
        } else {
            el
        }
    };
    div()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child("Tab moves · Type to filter logs · Esc closes"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_1p5()
                .child(button(
                    DiagnosticsControl::Refresh,
                    "diagnostics-refresh-btn",
                    "Refresh",
                    cx,
                ))
                .child(button(
                    DiagnosticsControl::Close,
                    "diagnostics-close-btn",
                    "Close",
                    cx,
                )),
        )
}

fn section(id: &'static str, title: &'static str, first: bool, pal: &GuiPalette) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Group)
        .aria_label(title)
        .pt_2()
        .pb_1()
        .when(!first, |el| {
            el.border_t_1().border_color(pal.border_hairline)
        })
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .pb_0p5()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(pal.text_secondary)
                .child(title),
        )
}

fn fact_row(
    id: SharedString,
    label: &'static str,
    value: &str,
    color: Hsla,
    pal: &GuiPalette,
) -> Stateful<Div> {
    let a11y_text = format!("{label}: {value}");
    div()
        .id(id)
        .role(gpui::Role::Label)
        .aria_label(a11y_text.clone())
        .aria_value(a11y_text)
        .flex()
        .flex_row()
        .items_baseline()
        .gap_3()
        .text_xs()
        .child(
            div()
                .w(px(128.0))
                .flex_shrink_0()
                .text_color(pal.text_secondary)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .font_family(MONO_FONT)
                .font_features(tabular_features())
                .text_color(color)
                .child(value.to_owned()),
        )
}

fn muted_line(id: &'static str, text: &str, pal: &GuiPalette) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Label)
        .aria_label(text.to_owned())
        .aria_value(text.to_owned())
        .text_xs()
        .text_color(pal.text_muted)
        .child(text.to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    use baro_core::diagnostics::{DiagnosticsVerdict, MetricDiagnosticStatus, RecoveryCode};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::HostId;

    use super::*;

    fn snapshot() -> SystemSnapshot {
        SimCollector::with_scenario(1, SimScenario::AgentsMemory)
            .preseed_history(3)
            .pop()
            .expect("sim snapshot")
    }

    fn subject(label: &str) -> DiagnosticsSubject {
        DiagnosticsSubject {
            label: label.to_owned(),
            origin: PeerOrigin::Local,
            endpoint_fingerprint: None,
        }
    }

    fn opened(label: &str, metric: Option<MetricId>) -> (DiagnosticsModal, u64) {
        let mut modal = DiagnosticsModal::new();
        let (generation, _) = modal.open(subject(label), metric);
        (modal, generation)
    }

    fn ready(job: DiagnosticsJob) -> Option<DiagnosticsReport> {
        match job {
            DiagnosticsJob::Ready(Ok(report)) => Some(*report),
            DiagnosticsJob::Ready(Err(_)) | DiagnosticsJob::Live(..) => None,
        }
    }

    fn live(job: DiagnosticsJob) -> Option<Box<DiagnoseRequest>> {
        match job {
            DiagnosticsJob::Live(request, _) => Some(request),
            DiagnosticsJob::Ready(_) => None,
        }
    }

    #[test]
    fn opening_shows_calm_loading_then_applies_report() {
        let (mut modal, generation) = opened("mbp-m4", None);
        assert!(modal.open);
        assert!(modal.report().is_none());
        let (text, tone) = modal.status_line();
        assert_eq!(text, "Collecting read-only facts from mbp-m4…");
        assert_eq!(tone, DiagnosticTone::Muted);

        let report = demo_diagnostics_report("mbp-m4", true, &snapshot());
        assert!(modal.finish(generation, Ok(report)));
        let (text, tone) = modal.status_line();
        assert!(text.starts_with("Degraded · "), "{text}");
        assert_eq!(tone, DiagnosticTone::Warning);
    }

    #[test]
    fn refresh_keeps_last_report_coalesces_inflight_and_cancels_on_close() {
        let snap = snapshot();
        let (mut modal, first) = opened("linux-ml", None);
        // Redundant refresh while initial fetch is still loading is coalesced.
        assert!(modal.begin_refresh().is_none());

        let report = demo_diagnostics_report("linux-ml", false, &snap);
        assert!(modal.finish(first, Ok(report.clone())));

        let (second, second_cancel) = modal.begin_refresh().expect("refresh starts when idle");
        assert!(
            modal.begin_refresh().is_none(),
            "coalesces while refreshing"
        );
        assert!(modal.report().is_some(), "layout keeps the last report");
        assert_eq!(modal.status_line().0, "Refreshing linux-ml…");
        assert!(!modal.finish(first, Err(String::from("late"))));
        assert!(!second_cancel.load(Ordering::Acquire));
        assert!(modal.finish(second, Err(String::from("timed out"))));
        assert_eq!(modal.status_line().0, "Diagnostics failed: timed out");
        assert_eq!(modal.status_line().1, DiagnosticTone::Error);

        let (third, third_cancel) = modal.begin_refresh().expect("third refresh");
        modal.close();
        assert!(
            third_cancel.load(Ordering::Acquire),
            "close cancels in-flight fetch"
        );
        assert!(
            !modal.finish(third, Ok(report)),
            "closed drawer ignores results"
        );
    }

    #[test]
    fn adhoc_labels_are_redacted_and_denied_or_offline_status_never_claims_healthy() {
        let mut modal = DiagnosticsModal::new();
        let (first_gen, _) = modal.open(subject("10.0.0.5:47621"), None);
        assert_eq!(modal.display_host_label(), "redacted-host");
        let loading = modal.status_line().0;
        assert!(!loading.contains("10.0.0.5"), "{loading}");
        assert!(loading.contains("redacted-host"), "{loading}");

        let snap = snapshot();
        for (scenario, expected_prefix) in [
            (
                DemoDiagnosticsScenario::Denied,
                "Access denied · no host details",
            ),
            (
                DemoDiagnosticsScenario::Revoked,
                "Access revoked · no host details",
            ),
            (
                DemoDiagnosticsScenario::Disconnected,
                "Unreachable · daemon did not answer",
            ),
            (DemoDiagnosticsScenario::Legacy, "Degraded ·"),
        ] {
            let report = demo_report(scenario, "lab", TargetKind::Remote, &snap);
            let _ = modal.open(subject("lab"), None);
            let active_gen = modal.generation;
            assert!(modal.finish(active_gen, Ok(report)));
            let (status, _) = modal.status_line();
            assert!(
                status.starts_with(expected_prefix),
                "{scenario:?}: expected {expected_prefix:?}, got {status:?}"
            );
            assert!(
                !status.contains("every expected reading is arriving"),
                "{scenario:?} must never claim readings are arriving: {status}"
            );
        }
        assert_ne!(first_gen, modal.generation);
    }

    #[test]
    fn reopening_another_host_clears_report_and_filter() {
        let (mut modal, generation) = opened("mbp-m4", None);
        let report = demo_diagnostics_report("mbp-m4", true, &snapshot());
        assert!(modal.finish(generation, Ok(report)));
        modal.paste("power");
        modal.close();

        let _ = modal.open(subject("mbp-m4"), None);
        assert_eq!(modal.filter(), "power", "same host keeps its filter");
        assert!(modal.report().is_some());

        let _ = modal.open(subject("linux-ml"), None);
        assert_eq!(modal.filter(), "");
        assert!(modal.report().is_none());
    }

    #[test]
    fn filter_typing_backspace_and_clear() {
        let (mut modal, generation) = opened("mbp-m4", None);
        let report = demo_diagnostics_report("mbp-m4", true, &snapshot());
        assert!(modal.finish(generation, Ok(report)));
        let total = modal.visible_logs().len();
        assert!(total >= 4, "demo degraded logs: {total}");

        for ch in ["P", "o", "w", "e", "r"] {
            assert_eq!(
                modal.handle_key(&ch.to_ascii_lowercase(), false, false, Some(ch)),
                DiagnosticsOutcome::Changed
            );
        }
        assert_eq!(modal.filter(), "Power");
        let shown = modal.visible_logs();
        assert_eq!(shown.len(), 1);
        assert!(shown.iter().all(|e| e.message.contains("Power counter")));

        assert_eq!(
            modal.handle_key("backspace", false, false, None),
            DiagnosticsOutcome::Changed
        );
        assert_eq!(modal.filter(), "Powe");
        assert_eq!(
            modal.handle_key("u", false, true, None),
            DiagnosticsOutcome::Changed
        );
        assert_eq!(modal.visible_logs().len(), total);
        assert_eq!(
            modal.handle_key("backspace", false, false, None),
            DiagnosticsOutcome::Ignored
        );
        modal.paste(&"x".repeat(200));
        assert_eq!(modal.filter().chars().count(), MAX_FILTER_CHARS);
    }

    #[test]
    fn keyboard_moves_focus_and_activates_buttons() {
        let (mut modal, _) = opened("mbp-m4", None);
        assert_eq!(modal.focused(), DiagnosticsControl::Filter);
        assert_eq!(
            modal.handle_key("enter", false, false, None),
            DiagnosticsOutcome::Ignored
        );
        let _ = modal.handle_key("tab", false, false, None);
        assert_eq!(modal.focused(), DiagnosticsControl::Refresh);
        assert_eq!(
            modal.handle_key("q", false, false, Some("q")),
            DiagnosticsOutcome::Ignored,
            "letters only type into the filter"
        );
        assert_eq!(
            modal.handle_key("j", false, false, Some("j")),
            DiagnosticsOutcome::Changed,
            "j scrolls when not typing in the filter"
        );
        assert_eq!(
            modal.handle_key("enter", false, false, None),
            DiagnosticsOutcome::Refresh
        );
        let _ = modal.handle_key("tab", false, false, None);
        assert_eq!(
            modal.handle_key("space", false, false, None),
            DiagnosticsOutcome::Close
        );
        let _ = modal.handle_key("tab", true, false, None);
        assert_eq!(modal.focused(), DiagnosticsControl::Refresh);
        let _ = modal.handle_key("tab", false, false, None);
        let _ = modal.handle_key("tab", false, false, None);
        assert_eq!(modal.focused(), DiagnosticsControl::Filter, "tab wraps");
        assert_eq!(
            modal.handle_key("escape", false, false, None),
            DiagnosticsOutcome::Close
        );
        assert_eq!(
            modal.handle_key("r", false, true, None),
            DiagnosticsOutcome::Refresh
        );
    }

    #[test]
    fn focus_metric_is_listed_first() {
        let (mut modal, generation) = opened("mbp-m4", Some(MetricId::CpuPower));
        let report = demo_diagnostics_report("mbp-m4", true, &snapshot());
        let total = report.metrics.len();
        assert!(modal.finish(generation, Ok(report)));
        let rows = modal.metric_rows();
        assert_eq!(rows.len(), total);
        let first = rows.first().expect("metric rows");
        assert_eq!(first.metric, MetricId::CpuPower);
        assert_eq!(
            first.status,
            MetricDiagnosticStatus::InsufficientPermissions
        );

        let (mut plain, generation) = opened("mbp-m4", None);
        let report = demo_diagnostics_report("mbp-m4", true, &snapshot());
        let order: Vec<MetricId> = report.metrics.iter().map(|m| m.metric).collect();
        assert!(plain.finish(generation, Ok(report)));
        let shown: Vec<MetricId> = plain.metric_rows().iter().map(|m| m.metric).collect();
        assert_eq!(shown, order, "report order without a focus metric");
    }

    #[test]
    fn demo_jobs_pick_scenario_by_host_without_network() {
        let snap = snapshot();
        let registry = HostRegistry::default();
        let plan = |label: &str, is_local: bool, snapshot: Option<&SystemSnapshot>| {
            plan_diagnostics_job(&DiagnosticsContext {
                label,
                origin: &PeerOrigin::Local,
                is_local,
                endpoints: &[],
                snapshot,
                demo: true,
                registry: &registry,
            })
        };
        let mbp = ready(plan("mbp-m4", true, Some(&snap))).expect("demo report is ready at once");
        assert_eq!(mbp.verdict, DiagnosticsVerdict::Degraded);
        assert_eq!(mbp.client.target_kind, TargetKind::Local);
        assert!(mbp.recovery.iter().all(|r| !r.summary.is_empty()));
        let linux =
            ready(plan("linux-ml", false, Some(&snap))).expect("demo report is ready at once");
        assert_eq!(linux.verdict, DiagnosticsVerdict::Healthy);
        assert_eq!(linux.client.target_kind, TargetKind::Remote);
        assert!(matches!(
            plan("linux-ml", false, None),
            DiagnosticsJob::Ready(Err(_))
        ));
    }

    #[test]
    fn live_jobs_target_the_peer_origin_and_local_routes() {
        let registry = HostRegistry::default();
        let key = HostId::new("lab").expect("host id");
        let tcp = Endpoint::parse("tcp://10.0.0.5:7070").expect("tcp endpoint");
        let backup_tcp = Endpoint::parse("tcp://10.0.0.6:7070").expect("backup tcp endpoint");
        let sock = PathBuf::from("/tmp/baro-test.sock");
        let unix = Endpoint::Unix(sock.clone());
        let cases = [
            (
                PeerOrigin::Local,
                Vec::new(),
                DiagnosticsTarget::Local { socket: None },
            ),
            (
                PeerOrigin::Local,
                vec![unix],
                DiagnosticsTarget::Local { socket: Some(sock) },
            ),
            (
                PeerOrigin::Local,
                vec![tcp.clone()],
                DiagnosticsTarget::Tcp(String::from("tcp://10.0.0.5:7070")),
            ),
            (
                PeerOrigin::Registry { key: key.clone() },
                vec![tcp.clone()],
                DiagnosticsTarget::Host(String::from("lab")),
            ),
            (
                PeerOrigin::CliAlias { label: key },
                vec![tcp.clone(), backup_tcp.clone()],
                DiagnosticsTarget::Endpoints {
                    label: String::from("lab"),
                    endpoints: vec![tcp.clone(), backup_tcp],
                },
            ),
            (
                PeerOrigin::CliAdHoc {
                    endpoints: vec![Endpoint::parse("ssh://buildrunner").expect("ssh endpoint")],
                },
                vec![Endpoint::parse("ssh://buildrunner").expect("ssh endpoint")],
                DiagnosticsTarget::Endpoints {
                    label: String::from("ssh-host"),
                    endpoints: vec![Endpoint::parse("ssh://buildrunner").expect("ssh endpoint")],
                },
            ),
            (
                PeerOrigin::CliAdHoc {
                    endpoints: vec![
                        Endpoint::parse(
                            "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                        )
                        .expect("pair endpoint"),
                    ],
                },
                vec![
                    Endpoint::parse(
                        "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    )
                    .expect("pair endpoint"),
                ],
                DiagnosticsTarget::Endpoints {
                    label: String::from("paired-host"),
                    endpoints: vec![
                        Endpoint::parse(
                            "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                        )
                        .expect("pair endpoint"),
                    ],
                },
            ),
            (
                PeerOrigin::CliAdHoc {
                    endpoints: vec![tcp.clone()],
                },
                vec![tcp.clone()],
                DiagnosticsTarget::Endpoints {
                    label: String::from("tcp-host"),
                    endpoints: vec![tcp],
                },
            ),
        ];
        for (origin, endpoints, expected) in cases {
            let job = plan_diagnostics_job(&DiagnosticsContext {
                label: "lab",
                origin: &origin,
                is_local: origin == PeerOrigin::Local,
                endpoints: &endpoints,
                snapshot: None,
                demo: false,
                registry: &registry,
            });
            let request = live(job).expect("live sessions diagnose off the UI thread");
            assert_eq!(request.target, expected);
            assert!(!request.dial_inactive);
        }
    }

    #[test]
    fn unavailable_metric_detection_and_recovery_omit_cli_commands() {
        let mut snap = snapshot();
        assert_eq!(
            unavailable_metric_for_reading(&snap, Metric::Gpu, "--"),
            Some(MetricId::Gpu)
        );
        assert_eq!(
            unavailable_metric_for_reading(&snap, Metric::Frame, "--"),
            Some(MetricId::FramePacing)
        );
        assert_eq!(
            unavailable_metric_for_reading(&snap, Metric::Cpu, "36%"),
            None
        );
        snap.cpu.power_w = None;
        assert_eq!(
            unavailable_metric_for_reading(&snap, Metric::Cpu, "36%"),
            Some(MetricId::CpuPower)
        );
        assert_eq!(
            unavailable_metric_for_reading(&snap, Metric::Network, "--"),
            None
        );

        let step = RecoveryGuidance::new(RecoveryCode::StartLocalDaemon, &[MetricId::CpuPower]);
        let rendered = recovery_detail_text(&step);
        assert!(rendered.contains("Affects CPU power."));
        assert!(
            !rendered.contains("baro "),
            "GUI recovery text must not emit CLI commands: {rendered}"
        );
    }
}
