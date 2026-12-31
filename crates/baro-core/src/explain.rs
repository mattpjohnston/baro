//! Deterministic 1-line workload bottleneck verdict engine (`baro.explain.v1`).
//!
//! Translates a point-in-time [`SystemSnapshot`] into a prioritized, single-line verdict
//! shared across the CLI (`baro explain`), TUI header banner, desktop GUI banner, and
//! Quick-Glance popover. All checks are pure, offline, and free of subprocesses or panics.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::lens::{Anomaly, EvaluatedView, evaluate};
use crate::types::{
    Bytes, CgroupSample, HealthState, Lens, ProcessSample, SystemSnapshot, format_rate,
};

/// Schema identifier for structured `baro explain --json` output.
pub const EXPLAIN_SCHEMA_ID: &str = "baro.explain.v1";
/// Schema identifier for structured redacted `baro explain --json` error documents.
pub const EXPLAIN_ERROR_SCHEMA_ID: &str = "baro.explain.error.v1";
/// Maximum sample age in milliseconds still considered fresh for live explanations.
pub const STALE_SAMPLE_AGE_MS: u64 = 10_000;

pub const DEFAULT_CPU_PSI_SOME_THRESHOLD: f32 = crate::lens::CPU_PSI_WARNING as f32;
const MEM_PSI_FULL_STALL: f32 = 5.0;
const IO_PSI_FULL_STALL: f32 = 5.0;
const CPU_PSI_FULL_STALL: f32 = 5.0;
const CGROUP_CPU_THROTTLE_PCT: f32 = 25.0;
const CGROUP_CPU_ACTIVE_PCT: f32 = 10.0;
const STORAGE_BUSY_SAT_PCT: f32 = 90.0;
const STORAGE_QDEPTH_SAT: f32 = 8.0;
const STORAGE_AWAIT_STALL_MS: f32 = 50.0;
const STORAGE_ACTIVE_BYTES_PER_SEC: u64 = 64 * 1024;
const GPU_VRAM_PRESSURE_PCT: u128 = 95;
const GPU_VRAM_STALL_PCT: u128 = 98;
const SWAP_THRASH_PCT: u128 = 90;
const RW_DOMINANCE_PCT: u128 = 70;
const NON_PSI_MEM_PRESSURE_STALL: f32 = 82.0;

/// Specialized lens anomalies that should take banner priority over generic bottlenecks
/// when their severity is at least equal.
const SPECIALIZED_BANNER_ANOMALIES: &[&str] = &[
    "Frame pacing spike",
    "Possible I/O-limited GPU workload",
    "GPU thermal or power throttling",
    "Hardware IRQ contention",
    "Hardware IRQ contention stall",
    "Network pressure",
    "Network packet drops or errors",
];

/// Priority-ordered bottleneck classification (first matching evidence wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BottleneckKind {
    OomKill,
    MemoryPressure,
    StorageSaturation,
    CpuSaturation,
    GpuBottleneck,
    HealthyHeadroom,
}

impl BottleneckKind {
    /// Hierarchy rank (`1` = highest priority OOM kill, `6` = healthy headroom).
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::OomKill => 1,
            Self::MemoryPressure => 2,
            Self::StorageSaturation => 3,
            Self::CpuSaturation => 4,
            Self::GpuBottleneck => 5,
            Self::HealthyHeadroom => 6,
        }
    }

    /// Returns `true` for active bottleneck tiers (`1..=5`).
    #[must_use]
    pub const fn is_bottleneck(self) -> bool {
        !matches!(self, Self::HealthyHeadroom)
    }

    /// Concise sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OomKill => "OOM kill",
            Self::MemoryPressure => "RAM exhaustion",
            Self::StorageSaturation => "Storage saturation",
            Self::CpuSaturation => "CPU saturation",
            Self::GpuBottleneck => "GPU bottleneck",
            Self::HealthyHeadroom => "Healthy headroom",
        }
    }
}

/// Whether the verdict was triggered at host level or isolated inside a leaf cgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictScope {
    Host,
    Cgroup,
}

/// Kind of entity associated with a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CulpritKind {
    Cgroup,
    Workload,
}

/// Leading cgroup or process associated with an active bottleneck verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictCulprit {
    pub kind: CulpritKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup_path: Option<String>,
    pub summary: String,
}

/// Deterministic 1-line workload bottleneck verdict derived from one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckVerdict {
    pub kind: BottleneckKind,
    pub scope: VerdictScope,
    pub state: HealthState,
    pub headline: String,
    pub detail: String,
    pub one_line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub culprit: Option<VerdictCulprit>,
    pub matched_rules: Vec<String>,
    pub unknowns: Vec<String>,
}

impl BottleneckVerdict {
    /// Quiet fallback verdict used when deserializing legacy `EvaluatedView` JSON payloads.
    #[must_use]
    pub fn healthy_default() -> Self {
        Self {
            kind: BottleneckKind::HealthyHeadroom,
            scope: VerdictScope::Host,
            state: HealthState::Healthy,
            headline: String::from(BottleneckKind::HealthyHeadroom.label()),
            detail: String::from("No resource constraints detected"),
            one_line: String::from("Healthy headroom · No resource constraints detected"),
            culprit: None,
            matched_rules: Vec::new(),
            unknowns: Vec::new(),
        }
    }

    /// Returns `true` when this verdict identifies an active resource bottleneck.
    #[must_use]
    pub const fn is_bottleneck(&self) -> bool {
        self.kind.is_bottleneck()
    }
}

/// Telemetry source that produced an [`ExplainReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainSourceKind {
    LiveDaemon,
    DirectCollector,
    RemoteHost,
    DemoSimulation,
}

impl ExplainSourceKind {
    /// Sentence-case label for text output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LiveDaemon => "live daemon",
            Self::DirectCollector => "direct collector",
            Self::RemoteHost => "remote host",
            Self::DemoSimulation => "demo simulation",
        }
    }
}

/// Flat headroom summary accompanying a [`BottleneckVerdict`] in `baro.explain.v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadroomSnapshot {
    pub cpu_used_pct: f32,
    pub logical_cores: u32,
    pub run_queue_len: u32,
    pub cpu_psi_some_avg10: Option<f32>,
    pub memory_used_pct: f32,
    pub memory_available_bytes: u64,
    pub memory_total_bytes: u64,
    pub memory_pressure_pct: f32,
    pub memory_psi_full_avg10: Option<f32>,
    pub swap_used_pct: Option<f32>,
    pub swap_out_pages_per_sec: Option<u64>,
    pub oom_kills_delta: Option<u64>,
    pub storage_busy_pct: f32,
    pub storage_read_bytes_per_sec: u64,
    pub storage_write_bytes_per_sec: u64,
    pub storage_await_ms: f32,
    pub storage_queue_depth: Option<f32>,
    pub storage_psi_full_avg10: Option<f32>,
    pub gpu_count: usize,
    pub max_gpu_vram_pct: Option<f32>,
    pub any_gpu_throttled: bool,
    pub active_cgroup_count: usize,
}

/// Full structured `baro.explain.v1` payload emitted by `baro explain --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainReport {
    pub schema: String,
    pub read_only: bool,
    pub host_id: String,
    pub os_name: String,
    pub source: ExplainSourceKind,
    pub timestamp_ms: u64,
    pub observed_at_ms: u64,
    pub sample_age_ms: u64,
    pub fresh: bool,
    pub health: HealthState,
    pub one_line: String,
    pub verdict: BottleneckVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens_anomaly: Option<Anomaly>,
    pub headroom: HeadroomSnapshot,
}

/// Borrowed headline and detail selected for TUI, desktop GUI, and Quick-Glance banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BannerVerdict<'a> {
    pub state: HealthState,
    pub title: &'a str,
    pub detail: &'a str,
    /// `true` when `ev.verdict` won the banner, `false` when `ev.anomaly` won.
    pub from_verdict: bool,
}

fn banner_verdict_from_parts<'a>(
    anomaly: Option<&'a Anomaly>,
    verdict: &'a BottleneckVerdict,
) -> BannerVerdict<'a> {
    if verdict.kind == BottleneckKind::OomKill {
        return BannerVerdict {
            state: verdict.state,
            title: verdict.headline.as_str(),
            detail: verdict.detail.as_str(),
            from_verdict: true,
        };
    }
    if let Some(a) = anomaly
        && (a.state > verdict.state
            || (a.state == verdict.state
                && SPECIALIZED_BANNER_ANOMALIES.contains(&a.title.as_str())))
    {
        return BannerVerdict {
            state: a.state,
            title: a.title.as_str(),
            detail: a.detail.as_str(),
            from_verdict: false,
        };
    }
    if verdict.is_bottleneck() {
        return BannerVerdict {
            state: verdict.state,
            title: verdict.headline.as_str(),
            detail: verdict.detail.as_str(),
            from_verdict: true,
        };
    }
    if let Some(a) = anomaly {
        return BannerVerdict {
            state: a.state,
            title: a.title.as_str(),
            detail: a.detail.as_str(),
            from_verdict: false,
        };
    }
    BannerVerdict {
        state: verdict.state,
        title: verdict.headline.as_str(),
        detail: verdict.detail.as_str(),
        from_verdict: true,
    }
}

/// Computes the single authoritative health state matching [`banner_verdict`].
#[must_use]
pub fn effective_banner_state(
    anomaly: Option<&Anomaly>,
    verdict: &BottleneckVerdict,
) -> HealthState {
    banner_verdict_from_parts(anomaly, verdict).state
}

/// Selects the banner copy for an [`EvaluatedView`], keeping `OomKill` first, allowing any
/// strictly higher-severity lens anomaly to win, and using specialized anomaly titles to break
/// equal-severity ties.
#[must_use]
pub fn banner_verdict(eval: &EvaluatedView) -> BannerVerdict<'_> {
    banner_verdict_from_parts(eval.anomaly.as_ref(), &eval.verdict)
}

/// Evaluates the deterministic 6-tier bottleneck verdict for `snapshot` with default thresholds.
#[must_use]
pub fn explain_snapshot(snapshot: &SystemSnapshot) -> BottleneckVerdict {
    explain_snapshot_with_thresholds(snapshot, DEFAULT_CPU_PSI_SOME_THRESHOLD)
}

/// Evaluates the deterministic 6-tier bottleneck verdict with an explicit CPU PSI `some` threshold.
#[must_use]
pub fn explain_snapshot_with_thresholds(
    snapshot: &SystemSnapshot,
    cpu_psi_some_threshold: f32,
) -> BottleneckVerdict {
    let unknowns = collect_unknowns(snapshot);
    if let Some(v) = check_oom(snapshot, &unknowns) {
        return v;
    }
    if let Some(v) = check_memory(snapshot, &unknowns) {
        return v;
    }
    if let Some(v) = check_storage(snapshot, &unknowns) {
        return v;
    }
    if let Some(v) = check_cpu(snapshot, &unknowns, cpu_psi_some_threshold) {
        return v;
    }
    if let Some(v) = check_gpu(snapshot, &unknowns) {
        return v;
    }
    build_healthy_verdict(snapshot, unknowns)
}

/// Builds a complete [`ExplainReport`] for `snapshot` with freshness and headroom context.
#[must_use]
pub fn build_explain_report(
    snapshot: &SystemSnapshot,
    source: ExplainSourceKind,
    observed_at_ms: u64,
) -> ExplainReport {
    let sample_age_ms = observed_at_ms.saturating_sub(snapshot.timestamp_ms);
    let fresh =
        matches!(source, ExplainSourceKind::DemoSimulation) || sample_age_ms <= STALE_SAMPLE_AGE_MS;
    let eval = evaluate(snapshot, Lens::General);
    let banner = banner_verdict(&eval);
    let base_line = if banner.detail.is_empty() {
        sanitize_inline_text(banner.title)
    } else {
        format!(
            "{} · {}",
            sanitize_inline_text(banner.title),
            sanitize_inline_text(banner.detail)
        )
    };
    let one_line = if fresh {
        base_line
    } else {
        format!("{base_line} (stale)")
    };
    let mut verdict = eval.verdict;
    if !fresh {
        verdict.unknowns.push(format!(
            "sample is stale ({:.1}s old); treat verdict as historical",
            sample_age_ms as f64 / 1000.0
        ));
    }
    let headroom = build_headroom(snapshot);
    ExplainReport {
        schema: String::from(EXPLAIN_SCHEMA_ID),
        read_only: true,
        host_id: sanitize_inline_text(snapshot.host.id.as_str()),
        os_name: sanitize_inline_text(&snapshot.host.os_name),
        source,
        timestamp_ms: snapshot.timestamp_ms,
        observed_at_ms,
        sample_age_ms,
        fresh,
        health: eval.health,
        one_line,
        verdict,
        lens_anomaly: eval.anomaly,
        headroom,
    }
}

/// Formats an [`ExplainReport`] as calm, borderless, sentence-case text.
#[must_use]
pub fn format_explain_report_text(report: &ExplainReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", report.one_line);
    let freshness = if report.fresh { "fresh" } else { "stale" };
    let _ = writeln!(
        out,
        "Host      {} ({}, {}, {:.1}s old, {freshness})",
        report.host_id,
        report.os_name,
        report.source.label(),
        report.sample_age_ms as f64 / 1000.0
    );
    let _ = writeln!(out, "Health    {}", report.health.label());
    let h = &report.headroom;
    let mut headroom_line = format!(
        "CPU {:.0}% ({}c, runq {}) · RAM {:.0}% used ({} avail) · Storage {:.0}% busy (R {}, W {}, {:.1}ms)",
        h.cpu_used_pct,
        h.logical_cores,
        h.run_queue_len,
        h.memory_used_pct,
        Bytes(h.memory_available_bytes).format_compact(),
        h.storage_busy_pct,
        format_rate(h.storage_read_bytes_per_sec),
        format_rate(h.storage_write_bytes_per_sec),
        h.storage_await_ms
    );
    if let Some(qd) = h.storage_queue_depth {
        let _ = write!(headroom_line, " · Q {qd:.1}");
    }
    if let Some(vram) = h.max_gpu_vram_pct {
        let _ = write!(headroom_line, " · GPU VRAM {vram:.0}%");
    }
    let _ = writeln!(out, "Headroom  {headroom_line}");
    if report.verdict.is_bottleneck() && !report.one_line.starts_with(&report.verdict.headline) {
        let _ = writeln!(out, "Verdict   {}", report.verdict.one_line);
    }
    if let Some(anomaly) = &report.lens_anomaly {
        let title = sanitize_inline_text(&anomaly.title);
        if !report.one_line.starts_with(&title) {
            let _ = writeln!(
                out,
                "Note      {title} ({}): {}",
                anomaly.state.label(),
                sanitize_inline_text(&anomaly.detail)
            );
        }
    }
    if !report.verdict.unknowns.is_empty() {
        let _ = writeln!(out, "Unknowns  {}", report.verdict.unknowns.join("; "));
    }
    out
}

fn check_oom(snapshot: &SystemSnapshot, unknowns: &[String]) -> Option<BottleneckVerdict> {
    let host_oom = snapshot.memory.oom_kills_delta.unwrap_or(0);
    let oom_cg = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.oom_kills_delta > 0)
        .max_by_key(|cg| (cg.is_leaf, cg.oom_kills_delta));
    if host_oom == 0 && oom_cg.is_none() {
        return None;
    }

    let mut rules = Vec::new();
    if host_oom > 0 {
        rules.push(format!("oom_kills_delta={host_oom}"));
    }
    let (scope, culprit, detail) = if let Some(cg) = oom_cg {
        let cg_name = sanitize_inline_text(cg.short_name());
        rules.push(format!("cgroup.oom_kills_delta={}", cg.oom_kills_delta));
        let detail = if host_oom > cg.oom_kills_delta {
            format!(
                "{host_oom} OOM kill(s) ({} in cgroup {cg_name})",
                cg.oom_kills_delta
            )
        } else {
            format!("{} OOM kill(s) in cgroup {cg_name}", cg.oom_kills_delta)
        };
        let scope = if host_oom == 0 {
            VerdictScope::Cgroup
        } else {
            VerdictScope::Host
        };
        let culprit = VerdictCulprit {
            kind: CulpritKind::Cgroup,
            name: cg_name.clone(),
            cgroup_path: Some(sanitize_inline_text(&cg.path)),
            summary: format!("{} kill(s)", cg.oom_kills_delta),
        };
        (scope, Some(culprit), detail)
    } else {
        let largest = top_process_by(snapshot, |p| p.rss.as_u64());
        let (culprit, detail) = largest.map_or_else(
            || (None, format!("{host_oom} OOM kill(s)")),
            |p| {
                let name = sanitize_inline_text(&p.name);
                let rss = p.rss.format_compact();
                (
                    Some(VerdictCulprit {
                        kind: CulpritKind::Workload,
                        name: name.clone(),
                        cgroup_path: None,
                        summary: format!("largest RSS {rss}"),
                    }),
                    format!("{host_oom} OOM kill(s) · largest RSS {name} ({rss})"),
                )
            },
        );
        (VerdictScope::Host, culprit, detail)
    };

    Some(make_verdict(
        BottleneckKind::OomKill,
        scope,
        HealthState::Stalled,
        "OOM kill",
        &detail,
        culprit,
        rules,
        unknowns,
    ))
}

fn check_memory(snapshot: &SystemSnapshot, unknowns: &[String]) -> Option<BottleneckVerdict> {
    let mem = &snapshot.memory;
    let psi_full = mem.psi.map(|p| p.full_avg10.value());
    let swap_total = mem.swap_total.as_u64();
    let swap_used = mem.swap_used.as_u64();
    let swap_pct = ratio_pct(swap_used, swap_total);
    let swap_out = mem.swap_out_pages_per_sec.unwrap_or(0);
    let swap_thrashing = swap_total > 0
        && u128::from(swap_used) * 100 >= u128::from(swap_total) * SWAP_THRASH_PCT
        && swap_out > 0;
    let host_psi_stall = psi_full.is_some_and(|v| v >= MEM_PSI_FULL_STALL);
    let non_psi_stall = mem.psi.is_none() && mem.pressure_pct.value() >= NON_PSI_MEM_PRESSURE_STALL;

    if host_psi_stall || swap_thrashing || non_psi_stall {
        let mut rules = Vec::new();
        let mut parts = Vec::new();
        if let Some(full) = psi_full
            && host_psi_stall
        {
            rules.push(format!("memory.psi.full_avg10={full:.1}%"));
            parts.push(format!("PSI {full:.1}% full"));
        }
        if swap_thrashing {
            rules.push(format!(
                "swap_used_pct={:.0}%,swap_out={swap_out}",
                swap_pct.unwrap_or(0.0)
            ));
            parts.push(format!(
                "swap {:.0}% ({swap_out}/s out)",
                swap_pct.unwrap_or(0.0)
            ));
        }
        if non_psi_stall {
            let score = mem.pressure_pct.value();
            rules.push(format!("memory.pressure_pct={score:.0}"));
            parts.push(format!("pressure {score:.0}/100"));
        }
        parts.push(format!("{} avail", mem.available.format_compact()));
        let (culprit, culprit_note) = top_memory_culprit(snapshot);
        if let Some(note) = culprit_note {
            parts.push(note);
        }
        let state = if host_psi_stall || non_psi_stall {
            HealthState::Stalled
        } else {
            HealthState::Pressured
        };
        let headline = if host_psi_stall || non_psi_stall {
            "RAM exhaustion"
        } else {
            "RAM thrashing"
        };
        return Some(make_verdict(
            BottleneckKind::MemoryPressure,
            VerdictScope::Host,
            state,
            headline,
            &parts.join(" · "),
            culprit,
            rules,
            unknowns,
        ));
    }

    check_cgroup_memory(snapshot, unknowns)
}

fn check_cgroup_memory(
    snapshot: &SystemSnapshot,
    unknowns: &[String],
) -> Option<BottleneckVerdict> {
    let mem = &snapshot.memory;
    let cgroup = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.is_leaf)
        .filter(|cg| {
            cg.memory_psi
                .is_some_and(|p| p.full_avg10.value() >= MEM_PSI_FULL_STALL)
                || cg.memory_max_events_delta > 0
                || cg.memory_high_events_delta > 0
        })
        .max_by(|a, b| {
            let a_full = a.memory_psi.map_or(0.0, |p| p.full_avg10.value());
            let b_full = b.memory_psi.map_or(0.0, |p| p.full_avg10.value());
            (a.memory_max_events_delta > 0)
                .cmp(&(b.memory_max_events_delta > 0))
                .then_with(|| a_full.total_cmp(&b_full))
                .then_with(|| a.memory_high_events_delta.cmp(&b.memory_high_events_delta))
        })?;

    let cg_name = sanitize_inline_text(cgroup.short_name());
    let cg_full = cgroup.memory_psi.map_or(0.0, |p| p.full_avg10.value());
    let is_stall = cgroup.memory_max_events_delta > 0 || cg_full >= MEM_PSI_FULL_STALL;
    let mut rules = Vec::new();
    let mut parts = vec![cg_name.clone()];
    if cgroup.memory_max_events_delta > 0 {
        rules.push(format!(
            "cgroup.memory_max_events_delta={}",
            cgroup.memory_max_events_delta
        ));
        parts.push(format!("max +{}", cgroup.memory_max_events_delta));
    }
    if cgroup.memory_high_events_delta > 0 {
        rules.push(format!(
            "cgroup.memory_high_events_delta={}",
            cgroup.memory_high_events_delta
        ));
        parts.push(format!("high +{}", cgroup.memory_high_events_delta));
    }
    if cg_full >= MEM_PSI_FULL_STALL {
        rules.push(format!("cgroup.memory_psi.full_avg10={cg_full:.1}%"));
        parts.push(format!("PSI {cg_full:.1}% full"));
    }
    parts.push(format!(
        "{} used (host {} avail)",
        cgroup.memory_current.format_compact(),
        mem.available.format_compact()
    ));
    let culprit = VerdictCulprit {
        kind: CulpritKind::Cgroup,
        name: cg_name,
        cgroup_path: Some(sanitize_inline_text(&cgroup.path)),
        summary: cgroup.memory_current.format_compact(),
    };
    Some(make_verdict(
        BottleneckKind::MemoryPressure,
        VerdictScope::Cgroup,
        if is_stall {
            HealthState::Stalled
        } else {
            HealthState::Pressured
        },
        "Cgroup memory pressure",
        &parts.join(" · "),
        Some(culprit),
        rules,
        unknowns,
    ))
}

fn check_storage(snapshot: &SystemSnapshot, unknowns: &[String]) -> Option<BottleneckVerdict> {
    let st = &snapshot.storage;
    let io_full = st.psi.map(|p| p.full_avg10.value());
    let busy = st.busy_pct.value();
    let qd = st.queue_depth.map(crate::types::NonNegF32::value);
    let await_ms = st.await_ms.value();
    let total_rw = st.read_bytes_per_sec.saturating_add(st.write_bytes_per_sec);

    let psi_stall = io_full.is_some_and(|v| v >= IO_PSI_FULL_STALL);
    let queued_sat = busy >= STORAGE_BUSY_SAT_PCT && qd.is_some_and(|q| q >= STORAGE_QDEPTH_SAT);
    let non_psi_stall = st.psi.is_none()
        && (total_rw >= STORAGE_ACTIVE_BYTES_PER_SEC || busy >= 5.0)
        && await_ms >= STORAGE_AWAIT_STALL_MS;

    if !psi_stall && !queued_sat && !non_psi_stall {
        return None;
    }

    let mut rules = Vec::new();
    let mut parts = Vec::new();
    if let Some(full) = io_full
        && psi_stall
    {
        rules.push(format!("storage.psi.full_avg10={full:.1}%"));
        parts.push(format!("IO PSI {full:.1}% full"));
    }
    if queued_sat && let Some(q) = qd {
        rules.push(format!("storage.busy_pct={busy:.0}%,queue_depth={q:.1}"));
        parts.push(format!("busy {busy:.0}% · Q {q:.1}"));
    } else if non_psi_stall {
        rules.push(format!("storage.await_ms={await_ms:.1}"));
        parts.push(format!("await {await_ms:.1}ms · busy {busy:.0}%"));
    }
    let mix = rw_mix_label(st.read_bytes_per_sec, st.write_bytes_per_sec);
    parts.push(format!(
        "{mix} (R {}, W {})",
        format_rate(st.read_bytes_per_sec),
        format_rate(st.write_bytes_per_sec)
    ));
    let (culprit, note) = top_io_culprit(snapshot);
    if let Some(n) = note {
        parts.push(n);
    }
    let state = if psi_stall || non_psi_stall || await_ms >= STORAGE_AWAIT_STALL_MS {
        HealthState::Stalled
    } else {
        HealthState::Pressured
    };
    Some(make_verdict(
        BottleneckKind::StorageSaturation,
        VerdictScope::Host,
        state,
        "Storage saturation",
        &parts.join(" · "),
        culprit,
        rules,
        unknowns,
    ))
}

fn check_cpu(
    snapshot: &SystemSnapshot,
    unknowns: &[String],
    cpu_psi_some_threshold: f32,
) -> Option<BottleneckVerdict> {
    let cpu = &snapshot.cpu;
    let cores = snapshot.logical_core_count();
    let psi_some = cpu.psi.map(|p| p.primary_some().value());
    let psi_full = cpu.psi.map(|p| p.full_avg10.value());
    let runq_sat = cores > 0 && cpu.run_queue_len > cores.saturating_mul(2);
    let psi_sat = psi_some.is_some_and(|v| v >= cpu_psi_some_threshold);

    if psi_sat || runq_sat {
        let mut rules = Vec::new();
        let mut parts = Vec::new();
        if let Some(some) = psi_some
            && psi_sat
        {
            rules.push(format!("cpu.psi.some_avg10={some:.1}%"));
            parts.push(format!("PSI {some:.1}% some"));
        }
        if runq_sat {
            rules.push(format!(
                "cpu.run_queue_len={} (>{} = 2*cores)",
                cpu.run_queue_len,
                cores.saturating_mul(2)
            ));
        }
        parts.push(format!(
            "runq {}/{}c · CPU {:.0}%",
            cpu.run_queue_len,
            cores,
            cpu.total_pct.value()
        ));
        let (culprit, note) = top_cpu_culprit(snapshot);
        if let Some(n) = note {
            parts.push(n);
        }
        let is_stall = psi_full.is_some_and(|v| v >= CPU_PSI_FULL_STALL)
            || (runq_sat && cpu.total_pct.value() >= 90.0);
        return Some(make_verdict(
            BottleneckKind::CpuSaturation,
            VerdictScope::Host,
            if is_stall {
                HealthState::Stalled
            } else {
                HealthState::Pressured
            },
            "CPU saturation",
            &parts.join(" · "),
            culprit,
            rules,
            unknowns,
        ));
    }

    let throttled_cg = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.is_leaf)
        .filter(|cg| {
            cg.cpu_pct.value() >= CGROUP_CPU_ACTIVE_PCT
                && cg
                    .cpu_throttled_pct
                    .is_some_and(|t| t.value() >= CGROUP_CPU_THROTTLE_PCT)
        })
        .max_by(|a, b| {
            let at = a
                .cpu_throttled_pct
                .map_or(0.0, crate::types::NonNegF32::value);
            let bt = b
                .cpu_throttled_pct
                .map_or(0.0, crate::types::NonNegF32::value);
            at.total_cmp(&bt)
        })?;
    let th_pct = throttled_cg
        .cpu_throttled_pct
        .map_or(0.0, crate::types::NonNegF32::value);
    let cg_name = sanitize_inline_text(throttled_cg.short_name());
    let detail = format!(
        "{cg_name} · {th_pct:.0}% throttled · {:.0}% CPU (host {:.0}%)",
        throttled_cg.cpu_pct.value(),
        cpu.total_pct.value()
    );
    let culprit = VerdictCulprit {
        kind: CulpritKind::Cgroup,
        name: cg_name,
        cgroup_path: Some(sanitize_inline_text(&throttled_cg.path)),
        summary: format!("{th_pct:.0}% throttled"),
    };
    Some(make_verdict(
        BottleneckKind::CpuSaturation,
        VerdictScope::Cgroup,
        HealthState::Pressured,
        "Cgroup CPU throttling",
        &detail,
        Some(culprit),
        vec![format!("cgroup.cpu_throttled_pct={th_pct:.0}%")],
        unknowns,
    ))
}

fn check_gpu(snapshot: &SystemSnapshot, unknowns: &[String]) -> Option<BottleneckVerdict> {
    let gpu = snapshot
        .gpus
        .iter()
        .filter(|g| {
            g.throttled
                || (g.vram_total.as_u64() > 0
                    && u128::from(g.vram_used.as_u64()) * 100
                        >= u128::from(g.vram_total.as_u64()) * GPU_VRAM_PRESSURE_PCT)
        })
        .max_by(|a, b| {
            let a_vram = ratio_pct(a.vram_used.as_u64(), a.vram_total.as_u64()).unwrap_or(0.0);
            let b_vram = ratio_pct(b.vram_used.as_u64(), b.vram_total.as_u64()).unwrap_or(0.0);
            let a_stall = a.vram_total.as_u64() > 0
                && u128::from(a.vram_used.as_u64()) * 100
                    >= u128::from(a.vram_total.as_u64()) * GPU_VRAM_STALL_PCT;
            let b_stall = b.vram_total.as_u64() > 0
                && u128::from(b.vram_used.as_u64()) * 100
                    >= u128::from(b.vram_total.as_u64()) * GPU_VRAM_STALL_PCT;
            a.throttled
                .cmp(&b.throttled)
                .then_with(|| a_stall.cmp(&b_stall))
                .then_with(|| a_vram.total_cmp(&b_vram))
        })?;
    let gpu_name = sanitize_inline_text(&gpu.name);
    let gpu_label = if snapshot.gpus.len() > 1 {
        format!("GPU {} ({gpu_name})", gpu.index)
    } else {
        gpu_name
    };
    let vram_pct = ratio_pct(gpu.vram_used.as_u64(), gpu.vram_total.as_u64());
    let vram_stall = gpu.vram_total.as_u64() > 0
        && u128::from(gpu.vram_used.as_u64()) * 100
            >= u128::from(gpu.vram_total.as_u64()) * GPU_VRAM_STALL_PCT;
    let mut rules = Vec::new();
    let mut parts = vec![gpu_label];
    if gpu.throttled {
        rules.push(format!("gpu[{}].throttled=true", gpu.index));
        parts.push(String::from("thermal/power throttling"));
    }
    if let Some(pct) = vram_pct
        && (u128::from(gpu.vram_used.as_u64()) * 100
            >= u128::from(gpu.vram_total.as_u64()) * GPU_VRAM_PRESSURE_PCT)
    {
        rules.push(format!("gpu[{}].vram_pct={pct:.0}%", gpu.index));
        parts.push(format!(
            "VRAM {pct:.0}% ({} / {})",
            gpu.vram_used.format_compact(),
            gpu.vram_total.format_compact()
        ));
    }
    let culprit = top_process_by(snapshot, |p| p.vram.as_u64()).map(|p| {
        let name = sanitize_inline_text(&p.name);
        let vram = p.vram.format_compact();
        parts.push(format!("{name} ({vram})"));
        VerdictCulprit {
            kind: CulpritKind::Workload,
            name,
            cgroup_path: None,
            summary: format!("VRAM {vram}"),
        }
    });
    let state = if gpu.throttled || vram_stall {
        HealthState::Stalled
    } else {
        HealthState::Pressured
    };
    Some(make_verdict(
        BottleneckKind::GpuBottleneck,
        VerdictScope::Host,
        state,
        "GPU bottleneck",
        &parts.join(" · "),
        culprit,
        rules,
        unknowns,
    ))
}

fn build_healthy_verdict(snapshot: &SystemSnapshot, unknowns: Vec<String>) -> BottleneckVerdict {
    let mut detail = format!(
        "CPU {:.0}% · {} RAM avail · storage {:.0}% busy",
        snapshot.cpu.total_pct.value(),
        snapshot.memory.available.format_compact(),
        snapshot.storage.busy_pct.value()
    );
    if let Some(pct) = max_gpu_vram_pct(snapshot) {
        let _ = write!(detail, " · GPU {pct:.0}% VRAM");
    }
    let headline = String::from(BottleneckKind::HealthyHeadroom.label());
    let one_line = format!("{headline} · {detail}");
    BottleneckVerdict {
        kind: BottleneckKind::HealthyHeadroom,
        scope: VerdictScope::Host,
        state: HealthState::Healthy,
        headline,
        detail,
        one_line,
        culprit: None,
        matched_rules: Vec::new(),
        unknowns,
    }
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-31): Internal verdict constructor maps directly onto BottleneckVerdict fields.
fn make_verdict(
    kind: BottleneckKind,
    scope: VerdictScope,
    state: HealthState,
    headline: &str,
    detail: &str,
    culprit: Option<VerdictCulprit>,
    matched_rules: Vec<String>,
    unknowns: &[String],
) -> BottleneckVerdict {
    let safe_headline = sanitize_inline_text(headline);
    let safe_detail = sanitize_inline_text(detail);
    let one_line = if safe_detail.is_empty() {
        safe_headline.clone()
    } else {
        format!("{safe_headline} · {safe_detail}")
    };
    BottleneckVerdict {
        kind,
        scope,
        state,
        headline: safe_headline,
        detail: safe_detail,
        one_line,
        culprit,
        matched_rules,
        unknowns: unknowns.to_vec(),
    }
}

fn top_memory_culprit(snapshot: &SystemSnapshot) -> (Option<VerdictCulprit>, Option<String>) {
    let top_cg = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.is_leaf && cg.memory_current.as_u64() > 0)
        .max_by(|a, b| {
            let af = a.memory_psi.map_or(0.0, |p| p.full_avg10.value());
            let bf = b.memory_psi.map_or(0.0, |p| p.full_avg10.value());
            af.total_cmp(&bf)
                .then_with(|| a.memory_current.cmp(&b.memory_current))
        });
    if let Some(cg) = top_cg {
        let name = sanitize_inline_text(cg.short_name());
        let used = cg.memory_current.format_compact();
        return (
            Some(VerdictCulprit {
                kind: CulpritKind::Cgroup,
                name: name.clone(),
                cgroup_path: Some(sanitize_inline_text(&cg.path)),
                summary: used.clone(),
            }),
            Some(format!("{name} ({used})")),
        );
    }
    top_process_by(snapshot, |p| p.rss.as_u64()).map_or((None, None), |p| {
        let name = sanitize_inline_text(&p.name);
        let rss = p.rss.format_compact();
        (
            Some(VerdictCulprit {
                kind: CulpritKind::Workload,
                name: name.clone(),
                cgroup_path: None,
                summary: rss.clone(),
            }),
            Some(format!("{name} ({rss})")),
        )
    })
}

fn top_io_culprit(snapshot: &SystemSnapshot) -> (Option<VerdictCulprit>, Option<String>) {
    let top_cg = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.is_leaf)
        .filter(|cg| {
            cg.io_read_bytes_per_sec
                .saturating_add(cg.io_write_bytes_per_sec)
                > 0
        })
        .max_by_key(|cg| {
            cg.io_read_bytes_per_sec
                .saturating_add(cg.io_write_bytes_per_sec)
        });
    if let Some(cg) = top_cg {
        let name = sanitize_inline_text(cg.short_name());
        let rate = format_rate(
            cg.io_read_bytes_per_sec
                .saturating_add(cg.io_write_bytes_per_sec),
        );
        return (
            Some(VerdictCulprit {
                kind: CulpritKind::Cgroup,
                name: name.clone(),
                cgroup_path: Some(sanitize_inline_text(&cg.path)),
                summary: rate.clone(),
            }),
            Some(format!("{name} ({rate})")),
        );
    }
    top_process_by(snapshot, |p| p.io_bytes_per_sec).map_or((None, None), |p| {
        let name = sanitize_inline_text(&p.name);
        let rate = format_rate(p.io_bytes_per_sec);
        (
            Some(VerdictCulprit {
                kind: CulpritKind::Workload,
                name: name.clone(),
                cgroup_path: None,
                summary: rate.clone(),
            }),
            Some(format!("{name} ({rate})")),
        )
    })
}

fn top_cpu_culprit(snapshot: &SystemSnapshot) -> (Option<VerdictCulprit>, Option<String>) {
    let top_cg = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.is_leaf && cg.cpu_pct.value() > 0.0)
        .max_by(|a, b| a.cpu_pct.cmp(&b.cpu_pct));
    if let Some(cg) = top_cg {
        let name = sanitize_inline_text(cg.short_name());
        let pct = format!("{:.0}% CPU", cg.cpu_pct.value());
        return (
            Some(VerdictCulprit {
                kind: CulpritKind::Cgroup,
                name: name.clone(),
                cgroup_path: Some(sanitize_inline_text(&cg.path)),
                summary: pct.clone(),
            }),
            Some(format!("{name} ({pct})")),
        );
    }
    top_process_by(snapshot, |p| (p.cpu_pct.value() * 100.0).round() as u64).map_or(
        (None, None),
        |p| {
            let name = sanitize_inline_text(&p.name);
            let pct = format!("{:.0}% CPU", p.cpu_pct.value());
            (
                Some(VerdictCulprit {
                    kind: CulpritKind::Workload,
                    name: name.clone(),
                    cgroup_path: None,
                    summary: pct.clone(),
                }),
                Some(format!("{name} ({pct})")),
            )
        },
    )
}

fn top_process_by(
    snapshot: &SystemSnapshot,
    metric: impl Fn(&ProcessSample) -> u64,
) -> Option<&ProcessSample> {
    snapshot
        .processes
        .iter()
        .filter(|p| metric(p) > 0)
        .max_by_key(|p| metric(p))
}

fn rw_mix_label(read_bps: u64, write_bps: u64) -> &'static str {
    let total = u128::from(read_bps).saturating_add(u128::from(write_bps));
    if total == 0 {
        "idle I/O"
    } else if u128::from(write_bps) * 100 >= total * RW_DOMINANCE_PCT {
        "write-heavy"
    } else if u128::from(read_bps) * 100 >= total * RW_DOMINANCE_PCT {
        "read-heavy"
    } else {
        "mixed R/W"
    }
}

pub(crate) fn ratio_pct(num: u64, den: u64) -> Option<f32> {
    if den == 0 {
        return None;
    }
    Some(((u128::from(num) as f64 / u128::from(den) as f64) * 100.0).clamp(0.0, 100.0) as f32)
}

pub(crate) fn max_gpu_vram_pct(snapshot: &SystemSnapshot) -> Option<f32> {
    snapshot
        .gpus
        .iter()
        .filter_map(|g| ratio_pct(g.vram_used.as_u64(), g.vram_total.as_u64()))
        .reduce(f32::max)
}

fn collect_unknowns(snapshot: &SystemSnapshot) -> Vec<String> {
    let mut unknowns = Vec::new();
    if snapshot.cpu.psi.is_none() && snapshot.memory.psi.is_none() && snapshot.storage.psi.is_none()
    {
        unknowns.push(String::from("PSI unavailable"));
    }
    if snapshot.memory.oom_kills_delta.is_none() {
        unknowns.push(String::from("OOM counter unavailable"));
    }
    if snapshot.storage.queue_depth.is_none() {
        unknowns.push(String::from("storage queue depth unavailable"));
    }
    if snapshot.gpus.is_empty() {
        unknowns.push(String::from("no GPU telemetry"));
    }
    if snapshot.host.os_name.starts_with("Linux") && snapshot.cgroups.is_empty() {
        unknowns.push(String::from("cgroup v2 telemetry unavailable"));
    }
    unknowns
}

fn build_headroom(snapshot: &SystemSnapshot) -> HeadroomSnapshot {
    let active_cgroup_count = snapshot
        .cgroups
        .iter()
        .filter(|cg| is_active_cgroup(cg))
        .count();
    HeadroomSnapshot {
        cpu_used_pct: snapshot.cpu.total_pct.value(),
        logical_cores: snapshot.logical_core_count(),
        run_queue_len: snapshot.cpu.run_queue_len,
        cpu_psi_some_avg10: snapshot.cpu.psi.map(|p| p.primary_some().value()),
        memory_used_pct: snapshot.memory.used_pct.value(),
        memory_available_bytes: snapshot.memory.available.as_u64(),
        memory_total_bytes: snapshot.memory.total.as_u64(),
        memory_pressure_pct: snapshot.memory.pressure_pct.value(),
        memory_psi_full_avg10: snapshot.memory.psi.map(|p| p.full_avg10.value()),
        swap_used_pct: ratio_pct(
            snapshot.memory.swap_used.as_u64(),
            snapshot.memory.swap_total.as_u64(),
        ),
        swap_out_pages_per_sec: snapshot.memory.swap_out_pages_per_sec,
        oom_kills_delta: snapshot.memory.oom_kills_delta,
        storage_busy_pct: snapshot.storage.busy_pct.value(),
        storage_read_bytes_per_sec: snapshot.storage.read_bytes_per_sec,
        storage_write_bytes_per_sec: snapshot.storage.write_bytes_per_sec,
        storage_await_ms: snapshot.storage.await_ms.value(),
        storage_queue_depth: snapshot
            .storage
            .queue_depth
            .map(crate::types::NonNegF32::value),
        storage_psi_full_avg10: snapshot.storage.psi.map(|p| p.full_avg10.value()),
        gpu_count: snapshot.gpus.len(),
        max_gpu_vram_pct: max_gpu_vram_pct(snapshot),
        any_gpu_throttled: snapshot.gpus.iter().any(|g| g.throttled),
        active_cgroup_count,
    }
}

fn is_active_cgroup(cg: &CgroupSample) -> bool {
    cg.oom_kills_delta > 0
        || cg.cpu_pct.value() > 0.0
        || cg.io_read_bytes_per_sec > 0
        || cg.io_write_bytes_per_sec > 0
        || cg.memory_current.as_u64() > 0
}

/// Strips ANSI CSI escape sequences and ASCII control characters so untrusted process or
/// cgroup names cannot inject newlines, carriage returns, or terminal escape codes into
/// single-line verdicts.
#[must_use]
pub fn sanitize_inline_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut last_was_space = false;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for esc in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&esc) {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        if ch == ' ' {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }
        out.push(ch);
        last_was_space = false;
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}
