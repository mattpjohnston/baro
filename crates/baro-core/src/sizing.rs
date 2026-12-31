//! Shared 48h/7d/30d rollup domain model, percentile math, and deterministic hardware-sizing evaluator.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::diagnostics::format_utc_timestamp_ms;
use crate::sim::SimScenario;

/// Versioned JSON schema identifier for [`SizingReport`].
pub const SIZING_SCHEMA_VERSION: &str = "baro.sizing.v1";

/// Default hard disk cap for the local SQLite WAL rollup database (32 MiB).
pub const DEFAULT_MAX_ROLLUP_DB_BYTES: u64 = 32 * 1024 * 1024;

/// 10-second rollup bucket width in milliseconds.
pub const TIER_10S_BUCKET_MS: u64 = 10_000;
/// 1-minute rollup bucket width in milliseconds.
pub const TIER_1M_BUCKET_MS: u64 = 60_000;
/// 5-minute rollup bucket width in milliseconds.
pub const TIER_5M_BUCKET_MS: u64 = 300_000;

/// Retention duration for 10-second rollups (48 hours).
pub const TIER_10S_RETENTION_MS: u64 = 48 * 60 * 60 * 1_000;
/// Retention duration for 1-minute rollups (7 days).
pub const TIER_1M_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
/// Retention duration for 5-minute rollups (30 days).
pub const TIER_5M_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1_000;

/// Maximum number of top cgroups returned inside a [`SizingReport`].
pub const MAX_REPORT_CGROUPS: usize = 10;

/// Rollup granularity stored in the local SQLite database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollupTier {
    #[serde(rename = "10s")]
    TenSec,
    #[serde(rename = "1m")]
    OneMin,
    #[serde(rename = "5m")]
    FiveMin,
}

impl RollupTier {
    /// Short stable label for display and JSON output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TenSec => "10s",
            Self::OneMin => "1m",
            Self::FiveMin => "5m",
        }
    }

    /// Bucket width in milliseconds.
    #[must_use]
    pub const fn bucket_ms(self) -> u64 {
        match self {
            Self::TenSec => TIER_10S_BUCKET_MS,
            Self::OneMin => TIER_1M_BUCKET_MS,
            Self::FiveMin => TIER_5M_BUCKET_MS,
        }
    }

    /// Retention duration in milliseconds.
    #[must_use]
    pub const fn retention_ms(self) -> u64 {
        match self {
            Self::TenSec => TIER_10S_RETENTION_MS,
            Self::OneMin => TIER_1M_RETENTION_MS,
            Self::FiveMin => TIER_5M_RETENTION_MS,
        }
    }
}

/// Requested time window for a hardware-sizing or Cede correlation query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizingWindow {
    Hours48,
    #[default]
    Days7,
    Days30,
    Custom {
        from_ms: u64,
        to_ms: u64,
    },
}

impl SizingWindow {
    /// Display label for the window.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Hours48 => String::from("48h"),
            Self::Days7 => String::from("7d"),
            Self::Days30 => String::from("30d"),
            Self::Custom { from_ms, to_ms } => format!("{from_ms}..{to_ms} ms"),
        }
    }

    /// Resolves half-open `[from_ms, to_ms]` bounds against `now_ms`.
    #[must_use]
    pub const fn resolve_bounds(self, now_ms: u64) -> (u64, u64) {
        match self {
            Self::Hours48 => (now_ms.saturating_sub(TIER_10S_RETENTION_MS), now_ms),
            Self::Days7 => (now_ms.saturating_sub(TIER_1M_RETENTION_MS), now_ms),
            Self::Days30 => (now_ms.saturating_sub(TIER_5M_RETENTION_MS), now_ms),
            Self::Custom { from_ms, to_ms } => (from_ms, to_ms),
        }
    }

    /// Picks the highest-resolution tier whose retention covers `from_ms`.
    #[must_use]
    pub const fn preferred_tier(self, now_ms: u64) -> RollupTier {
        let (from_ms, _to_ms) = self.resolve_bounds(now_ms);
        if from_ms >= now_ms.saturating_sub(TIER_10S_RETENTION_MS) {
            RollupTier::TenSec
        } else if from_ms >= now_ms.saturating_sub(TIER_1M_RETENTION_MS) {
            RollupTier::OneMin
        } else {
            RollupTier::FiveMin
        }
    }
}

/// Deterministic sizing verdict level for one subsystem or the whole host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizingVerdictLevel {
    InsufficientData,
    Headroom,
    Watch,
    UpgradeRecommended,
}

impl SizingVerdictLevel {
    /// Sentence-case label for terminal and desktop rendering.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::InsufficientData => "Insufficient data",
            Self::Headroom => "Headroom",
            Self::Watch => "Watch",
            Self::UpgradeRecommended => "Upgrade recommended",
        }
    }
}

/// Nearest-rank distribution summary across finite observations.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    pub p50: f32,
    pub p95: f32,
    pub p99: f32,
    pub max: f32,
}

/// Computes nearest-rank p50, p95, p99, and max over finite values without panicking.
#[must_use]
pub fn compute_percentiles(values: &[f32]) -> Option<Percentiles> {
    let mut finite: Vec<f32> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.is_empty() {
        return None;
    }
    let len = finite.len();
    let max = finite.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let rank_idx = |pct: usize| -> usize {
        len.saturating_mul(pct)
            .div_ceil(100)
            .max(1)
            .saturating_sub(1)
            .min(len.saturating_sub(1))
    };
    let idx_99 = rank_idx(99);
    let idx_95 = rank_idx(95);
    let idx_50 = rank_idx(50);
    let (_, p99_ref, _) = finite.select_nth_unstable_by(idx_99, f32::total_cmp);
    let p99 = *p99_ref;
    let p95 = if idx_95 == idx_99 {
        p99
    } else if let Some(prefix) = finite.get_mut(..idx_99) {
        let (_, p95_ref, _) = prefix.select_nth_unstable_by(idx_95, f32::total_cmp);
        *p95_ref
    } else {
        p99
    };
    let p50 = if idx_50 == idx_95 {
        p95
    } else if let Some(prefix) = finite.get_mut(..idx_95) {
        let (_, p50_ref, _) = prefix.select_nth_unstable_by(idx_50, f32::total_cmp);
        *p50_ref
    } else {
        p95
    };
    Some(Percentiles { p50, p95, p99, max })
}

/// Aggregated host telemetry bucket stored in SQLite (`rollup_10s`, `rollup_1m`, `rollup_5m`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RollupBucket {
    pub ts_ms: u64,
    pub sample_count: u32,
    pub cpu_pct_avg: f32,
    pub cpu_pct_max: f32,
    pub cpu_psi_some_avg: Option<f32>,
    pub cpu_psi_some_max: Option<f32>,
    pub run_queue_avg: f32,
    pub run_queue_max: u32,
    pub mem_used_bytes_avg: u64,
    pub mem_used_bytes_max: u64,
    pub mem_total_bytes: u64,
    pub swap_used_bytes_avg: u64,
    pub swap_used_bytes_max: u64,
    pub swap_total_bytes: u64,
    pub mem_psi_some_avg: Option<f32>,
    pub mem_psi_full_avg: Option<f32>,
    pub swap_in_pg_s_avg: Option<f32>,
    pub swap_out_pg_s_avg: Option<f32>,
    pub majflt_s_avg: Option<f32>,
    pub oom_kills_sum: u64,
    pub disk_read_bps_avg: u64,
    pub disk_write_bps_avg: u64,
    pub disk_busy_pct_avg: f32,
    pub disk_await_ms_avg: f32,
    pub disk_qdepth_avg: Option<f32>,
    pub io_psi_full_avg: Option<f32>,
    pub gpu_util_pct_avg: Option<f32>,
    pub gpu_vram_used_bytes_max: Option<u64>,
    pub gpu_vram_total_bytes: Option<u64>,
    pub gpu_throttled_samples: u32,
}

/// Aggregated top-cgroup sample stored in `cgroup_rollup_1m` / `cgroup_rollup_5m`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CgroupRollupSample {
    pub ts_ms: u64,
    pub path: Arc<str>,
    pub sample_count: u32,
    pub cpu_pct_avg: f32,
    pub cpu_pct_max: f32,
    pub mem_current_bytes_max: u64,
    pub mem_peak_bytes_max: Option<u64>,
    pub mem_psi_some_avg: Option<f32>,
    pub io_read_bps_avg: u64,
    pub io_write_bps_avg: u64,
    pub oom_kills_sum: u64,
}

/// Discrete pressure or OOM event persisted in `events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollupEvent {
    pub ts_ms: u64,
    pub kind: String,
    pub severity: String,
    pub cgroup_path: Option<String>,
    pub detail: String,
}

/// Host hardware metadata persisted in SQLite `meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizingHostMeta {
    pub host_id: String,
    pub os_name: String,
    pub cpu_model: String,
    pub logical_cores: u32,
    pub mem_total_bytes: u64,
    pub swap_total_bytes: u64,
    pub gpu_name: Option<String>,
    pub gpu_vram_total_bytes: Option<u64>,
}

/// Inputs passed to [`evaluate_sizing_report`].
#[derive(Debug, Clone, Copy)]
pub struct SizingQueryInput<'a> {
    pub host: Option<&'a SizingHostMeta>,
    pub window: SizingWindow,
    pub from_ms: u64,
    pub to_ms: u64,
    pub tier: Option<RollupTier>,
    pub cgroup_filter: Option<&'a str>,
    pub buckets: &'a [RollupBucket],
    pub cgroups: &'a [CgroupRollupSample],
    pub precomputed_cgroups: Option<&'a [CgroupSizingSummary]>,
    pub events: &'a [RollupEvent],
    pub total_event_count: Option<usize>,
}

/// Aggregated sizing metrics for CPU contention and utilization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuSizingSummary {
    pub verdict: SizingVerdictLevel,
    pub logical_cores: u32,
    pub utilization_pct: Option<Percentiles>,
    pub run_queue: Option<Percentiles>,
    pub psi_some_pct: Option<Percentiles>,
    pub note: String,
}

/// Aggregated sizing metrics for RAM, swap, major faults, and OOM kills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemorySizingSummary {
    pub verdict: SizingVerdictLevel,
    pub total_gib: f32,
    pub swap_total_gib: f32,
    pub used_pct: Option<Percentiles>,
    pub ram_plus_swap_pct: Option<Percentiles>,
    pub psi_some_pct: Option<Percentiles>,
    pub psi_full_pct: Option<Percentiles>,
    pub swap_out_pg_s: Option<Percentiles>,
    pub major_faults_s: Option<Percentiles>,
    pub oom_kills_total: u64,
    pub suggested_ram_gib: Option<u64>,
    pub note: String,
}

/// Aggregated sizing metrics for block storage latency, queue depth, and utilization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageSizingSummary {
    pub verdict: SizingVerdictLevel,
    pub busy_pct: Option<Percentiles>,
    pub await_ms: Option<Percentiles>,
    pub queue_depth: Option<Percentiles>,
    pub io_psi_full_pct: Option<Percentiles>,
    pub read_bps_p95: Option<u64>,
    pub write_bps_p95: Option<u64>,
    pub note: String,
}

/// Aggregated sizing metrics for GPU utilization, VRAM headroom, and throttling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuSizingSummary {
    pub verdict: SizingVerdictLevel,
    pub name: Option<String>,
    pub vram_total_gib: Option<f32>,
    pub utilization_pct: Option<Percentiles>,
    pub vram_used_pct: Option<Percentiles>,
    pub throttled_samples: u64,
    pub total_samples: u64,
    pub note: String,
}

/// Rolled-up contention summary for one cgroup v2 path across the queried window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CgroupSizingSummary {
    pub path: String,
    pub buckets_seen: u32,
    pub cpu_pct: Option<Percentiles>,
    pub memory_peak_gib: f32,
    pub mem_psi_some_pct: Option<Percentiles>,
    pub io_read_bps_avg: u64,
    pub io_write_bps_avg: u64,
    pub oom_kills_total: u64,
}

/// Concise subsystem finding line shared across CLI, TUI, and GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemSizingFinding {
    pub subsystem: String,
    pub verdict: SizingVerdictLevel,
    pub summary: String,
}

/// Shared hardware-sizing and Cede-correlation report (`baro.sizing.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SizingReport {
    pub schema: String,
    pub host: Option<SizingHostMeta>,
    pub window_label: String,
    pub from_ms: u64,
    pub to_ms: u64,
    pub tier: Option<RollupTier>,
    pub bucket_count: usize,
    pub cgroup_filter: Option<String>,
    pub overall: SizingVerdictLevel,
    pub cpu: CpuSizingSummary,
    pub memory: MemorySizingSummary,
    pub storage: StorageSizingSummary,
    pub gpu: GpuSizingSummary,
    pub findings: Vec<SubsystemSizingFinding>,
    pub top_cgroups: Vec<CgroupSizingSummary>,
    pub events: Vec<RollupEvent>,
    pub event_count: usize,
}

/// Matches a cgroup path against a filter pattern (case-insensitive substring or `*` glob).
#[must_use]
pub fn cgroup_matches_filter(path: &str, pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return true;
    }
    let hay = path.to_ascii_lowercase();
    let needle = trimmed.to_ascii_lowercase();
    if !needle.contains('*') {
        return hay.contains(&needle);
    }
    wildcard_match(hay.as_bytes(), needle.as_bytes())
}

fn wildcard_match(text: &[u8], pattern: &[u8]) -> bool {
    let (mut ti, mut pi) = (0_usize, 0_usize);
    let mut star: Option<usize> = None;
    let mut match_ti = 0_usize;
    while ti < text.len() {
        if let Some(&pb) = pattern.get(pi)
            && pb == b'*'
        {
            star = Some(pi);
            pi = pi.saturating_add(1);
            match_ti = ti;
        } else if let (Some(&tb), Some(&pb)) = (text.get(ti), pattern.get(pi))
            && tb == pb
        {
            ti = ti.saturating_add(1);
            pi = pi.saturating_add(1);
        } else if let Some(star_idx) = star {
            pi = star_idx.saturating_add(1);
            match_ti = match_ti.saturating_add(1);
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pattern.get(pi).is_some_and(|&b| b == b'*') {
        pi = pi.saturating_add(1);
    }
    pi == pattern.len()
}

fn next_ram_tier_gib(current_gib: f32) -> u64 {
    let tiers = [16_u64, 32, 64, 128, 256, 512, 1024];
    for tier in tiers {
        if (tier as f32) > current_gib * 1.15 {
            return tier;
        }
    }
    ((current_gib.max(1.0) * 2.0).ceil() as u64).max(16)
}

fn bytes_to_gib(bytes: u64) -> f32 {
    bytes as f32 / (1_073_741_824.0_f32)
}

/// Evaluates rollup buckets, cgroup rollups, and events into a deterministic [`SizingReport`].
#[must_use]
pub fn evaluate_sizing_report(input: SizingQueryInput<'_>) -> SizingReport {
    let cgroup_filter = input
        .cgroup_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if input.buckets.is_empty() {
        return empty_sizing_report(input, cgroup_filter);
    }

    let logical_cores = input.host.map_or(0, |h| h.logical_cores);
    let cpu = evaluate_cpu(input.buckets, logical_cores);
    let memory = evaluate_memory(input.buckets, input.host);
    let storage = evaluate_storage(input.buckets);
    let gpu = evaluate_gpu(input.buckets, input.host);

    let top_cgroups = if let Some(pre) = input.precomputed_cgroups {
        let mut out: Vec<CgroupSizingSummary> = pre
            .iter()
            .filter(|cg| {
                cgroup_filter
                    .as_deref()
                    .is_none_or(|pat| cgroup_matches_filter(&cg.path, pat))
            })
            .cloned()
            .collect();
        sort_and_truncate_cgroups(&mut out);
        out
    } else {
        aggregate_cgroups(input.cgroups, cgroup_filter.as_deref())
    };
    let filtered_events: Vec<RollupEvent> = input
        .events
        .iter()
        .filter(|ev| match cgroup_filter.as_deref() {
            None => true,
            Some(pat) => ev
                .cgroup_path
                .as_deref()
                .is_some_and(|p| cgroup_matches_filter(p, pat)),
        })
        .cloned()
        .collect();
    let event_count = input.total_event_count.unwrap_or(filtered_events.len());

    let findings = vec![
        SubsystemSizingFinding {
            subsystem: String::from("Memory"),
            verdict: memory.verdict,
            summary: memory.note.clone(),
        },
        SubsystemSizingFinding {
            subsystem: String::from("CPU"),
            verdict: cpu.verdict,
            summary: cpu.note.clone(),
        },
        SubsystemSizingFinding {
            subsystem: String::from("Storage"),
            verdict: storage.verdict,
            summary: storage.note.clone(),
        },
        SubsystemSizingFinding {
            subsystem: String::from("GPU"),
            verdict: gpu.verdict,
            summary: gpu.note.clone(),
        },
    ];
    let overall = [memory.verdict, cpu.verdict, storage.verdict, gpu.verdict]
        .into_iter()
        .max()
        .unwrap_or(SizingVerdictLevel::InsufficientData);

    SizingReport {
        schema: String::from(SIZING_SCHEMA_VERSION),
        host: input.host.cloned(),
        window_label: input.window.label(),
        from_ms: input.from_ms,
        to_ms: input.to_ms,
        tier: input.tier,
        bucket_count: input.buckets.len(),
        cgroup_filter,
        overall,
        cpu,
        memory,
        storage,
        gpu,
        findings,
        top_cgroups,
        events: filtered_events,
        event_count,
    }
}

fn empty_sizing_report(input: SizingQueryInput<'_>, cgroup_filter: Option<String>) -> SizingReport {
    let insufficient = SizingVerdictLevel::InsufficientData;
    let empty_note = String::from("No rollup samples recorded for this window yet");
    let total_gib = input.host.map_or(0.0, |h| bytes_to_gib(h.mem_total_bytes));
    let swap_total_gib = input.host.map_or(0.0, |h| bytes_to_gib(h.swap_total_bytes));
    SizingReport {
        schema: String::from(SIZING_SCHEMA_VERSION),
        host: input.host.cloned(),
        window_label: input.window.label(),
        from_ms: input.from_ms,
        to_ms: input.to_ms,
        tier: input.tier,
        bucket_count: 0,
        cgroup_filter,
        overall: insufficient,
        cpu: CpuSizingSummary {
            verdict: insufficient,
            logical_cores: input.host.map_or(0, |h| h.logical_cores),
            utilization_pct: None,
            run_queue: None,
            psi_some_pct: None,
            note: empty_note.clone(),
        },
        memory: MemorySizingSummary {
            verdict: insufficient,
            total_gib,
            swap_total_gib,
            used_pct: None,
            ram_plus_swap_pct: None,
            psi_some_pct: None,
            psi_full_pct: None,
            swap_out_pg_s: None,
            major_faults_s: None,
            oom_kills_total: 0,
            suggested_ram_gib: None,
            note: empty_note.clone(),
        },
        storage: StorageSizingSummary {
            verdict: insufficient,
            busy_pct: None,
            await_ms: None,
            queue_depth: None,
            io_psi_full_pct: None,
            read_bps_p95: None,
            write_bps_p95: None,
            note: empty_note.clone(),
        },
        gpu: GpuSizingSummary {
            verdict: insufficient,
            name: input.host.and_then(|h| h.gpu_name.clone()),
            vram_total_gib: input
                .host
                .and_then(|h| h.gpu_vram_total_bytes)
                .map(bytes_to_gib),
            utilization_pct: None,
            vram_used_pct: None,
            throttled_samples: 0,
            total_samples: 0,
            note: empty_note.clone(),
        },
        findings: vec![SubsystemSizingFinding {
            subsystem: String::from("History"),
            verdict: insufficient,
            summary: empty_note,
        }],
        top_cgroups: Vec::new(),
        events: Vec::new(),
        event_count: 0,
    }
}

fn evaluate_cpu(buckets: &[RollupBucket], logical_cores: u32) -> CpuSizingSummary {
    let util_vals: Vec<f32> = buckets.iter().map(|b| b.cpu_pct_avg).collect();
    let runq_vals: Vec<f32> = buckets.iter().map(|b| b.run_queue_avg).collect();
    let psi_vals: Vec<f32> = buckets.iter().filter_map(|b| b.cpu_psi_some_avg).collect();
    let utilization_pct = compute_percentiles(&util_vals);
    let run_queue = compute_percentiles(&runq_vals);
    let psi_some_pct = compute_percentiles(&psi_vals);

    let psi_p95 = psi_some_pct.map_or(0.0, |p| p.p95);
    let util_p95 = utilization_pct.map_or(0.0, |p| p.p95);
    let runq_p95 = run_queue.map_or(0.0, |p| p.p95);

    let (verdict, note) = if psi_p95 >= 20.0
        || (logical_cores > 0 && runq_p95 > logical_cores as f32 * 2.0 && util_p95 >= 85.0)
    {
        (
            SizingVerdictLevel::UpgradeRecommended,
            format!("CPU contention sustained (p95 util {util_p95:.0}%, runq {runq_p95:.1})"),
        )
    } else if psi_p95 >= 5.0 || util_p95 >= 80.0 {
        (
            SizingVerdictLevel::Watch,
            format!("Elevated CPU load (p95 util {util_p95:.0}%, runq {runq_p95:.1})"),
        )
    } else {
        (
            SizingVerdictLevel::Headroom,
            format!("Comfortable CPU headroom (p95 util {util_p95:.0}%)"),
        )
    };
    CpuSizingSummary {
        verdict,
        logical_cores,
        utilization_pct,
        run_queue,
        psi_some_pct,
        note,
    }
}

fn evaluate_memory(buckets: &[RollupBucket], host: Option<&SizingHostMeta>) -> MemorySizingSummary {
    let mem_total_bytes = host
        .map(|h| h.mem_total_bytes)
        .filter(|&b| b > 0)
        .unwrap_or_else(|| buckets.iter().map(|b| b.mem_total_bytes).max().unwrap_or(0));
    let swap_total_bytes = host
        .map(|h| h.swap_total_bytes)
        .filter(|&b| b > 0)
        .unwrap_or_else(|| {
            buckets
                .iter()
                .map(|b| b.swap_total_bytes)
                .max()
                .unwrap_or(0)
        });

    let used_pct_vals: Vec<f32> = buckets
        .iter()
        .filter(|b| b.mem_total_bytes > 0)
        .map(|b| (b.mem_used_bytes_avg as f64 / b.mem_total_bytes as f64 * 100.0) as f32)
        .collect();
    let ram_swap_vals: Vec<f32> = buckets
        .iter()
        .filter(|b| b.mem_total_bytes > 0)
        .map(|b| {
            let combined = b.mem_used_bytes_max.saturating_add(b.swap_used_bytes_max);
            (combined as f64 / b.mem_total_bytes as f64 * 100.0) as f32
        })
        .collect();
    let psi_some_vals: Vec<f32> = buckets.iter().filter_map(|b| b.mem_psi_some_avg).collect();
    let psi_full_vals: Vec<f32> = buckets.iter().filter_map(|b| b.mem_psi_full_avg).collect();
    let swap_out_vals: Vec<f32> = buckets.iter().filter_map(|b| b.swap_out_pg_s_avg).collect();
    let majflt_vals: Vec<f32> = buckets.iter().filter_map(|b| b.majflt_s_avg).collect();

    let used_pct = compute_percentiles(&used_pct_vals);
    let ram_plus_swap_pct = compute_percentiles(&ram_swap_vals);
    let psi_some_pct = compute_percentiles(&psi_some_vals);
    let psi_full_pct = compute_percentiles(&psi_full_vals);
    let swap_out_pg_s = compute_percentiles(&swap_out_vals);
    let major_faults_s = compute_percentiles(&majflt_vals);
    let oom_kills_total: u64 = buckets.iter().map(|b| b.oom_kills_sum).sum();

    let total_gib = bytes_to_gib(mem_total_bytes);
    let swap_total_gib = bytes_to_gib(swap_total_bytes);
    let ram_p95 = used_pct.map_or(0.0, |p| p.p95);
    let ram_swap_p99 = ram_plus_swap_pct.map_or(0.0, |p| p.p99);
    let psi_some_p95 = psi_some_pct.map_or(0.0, |p| p.p95);
    let psi_full_p95 = psi_full_pct.map_or(0.0, |p| p.p95);
    let swap_out_p95 = swap_out_pg_s.map_or(0.0, |p| p.p95);

    let (verdict, suggested_ram_gib, note) = if oom_kills_total > 0
        || psi_full_p95 >= 5.0
        || (ram_swap_p99 >= 95.0 && swap_out_p95 >= 5.0)
    {
        let next = next_ram_tier_gib(total_gib);
        (
            SizingVerdictLevel::UpgradeRecommended,
            Some(next),
            format!(
                "Memory pressure detected (p99 RAM+swap {ram_swap_p99:.0}%, OOM {oom_kills_total}); consider {next} GiB"
            ),
        )
    } else if ram_p95 >= 85.0 || swap_out_p95 >= 1.0 || psi_some_p95 >= 5.0 {
        (
            SizingVerdictLevel::Watch,
            None,
            format!(
                "Tight memory headroom (p95 RAM {ram_p95:.0}%, p95 swap-out {swap_out_p95:.1} pg/s)"
            ),
        )
    } else {
        (
            SizingVerdictLevel::Headroom,
            None,
            format!("Healthy memory headroom (p95 RAM {ram_p95:.0}%)"),
        )
    };
    MemorySizingSummary {
        verdict,
        total_gib,
        swap_total_gib,
        used_pct,
        ram_plus_swap_pct,
        psi_some_pct,
        psi_full_pct,
        swap_out_pg_s,
        major_faults_s,
        oom_kills_total,
        suggested_ram_gib,
        note,
    }
}

fn evaluate_storage(buckets: &[RollupBucket]) -> StorageSizingSummary {
    let busy_vals: Vec<f32> = buckets.iter().map(|b| b.disk_busy_pct_avg).collect();
    let await_vals: Vec<f32> = buckets.iter().map(|b| b.disk_await_ms_avg).collect();
    let qdepth_vals: Vec<f32> = buckets.iter().filter_map(|b| b.disk_qdepth_avg).collect();
    let io_psi_vals: Vec<f32> = buckets.iter().filter_map(|b| b.io_psi_full_avg).collect();
    let read_vals: Vec<f32> = buckets.iter().map(|b| b.disk_read_bps_avg as f32).collect();
    let write_vals: Vec<f32> = buckets
        .iter()
        .map(|b| b.disk_write_bps_avg as f32)
        .collect();

    let busy_pct = compute_percentiles(&busy_vals);
    let await_ms = compute_percentiles(&await_vals);
    let queue_depth = compute_percentiles(&qdepth_vals);
    let io_psi_full_pct = compute_percentiles(&io_psi_vals);
    let read_bps_p95 = compute_percentiles(&read_vals).map(|p| p.p95.max(0.0) as u64);
    let write_bps_p95 = compute_percentiles(&write_vals).map(|p| p.p95.max(0.0) as u64);

    let busy_p95 = busy_pct.map_or(0.0, |p| p.p95);
    let await_p95 = await_ms.map_or(0.0, |p| p.p95);
    let qd_p95 = queue_depth.map_or(0.0, |p| p.p95);
    let io_psi_p95 = io_psi_full_pct.map_or(0.0, |p| p.p95);

    let (verdict, note) =
        if io_psi_p95 >= 5.0 || (await_p95 >= 20.0 && qd_p95 >= 8.0) || busy_p95 >= 90.0 {
            let mut msg =
                format!("Storage saturation (p95 busy {busy_p95:.0}%, await {await_p95:.1} ms");
            if queue_depth.is_some() {
                let _ = write!(msg, ", qdepth {qd_p95:.1}");
            }
            msg.push(')');
            (SizingVerdictLevel::UpgradeRecommended, msg)
        } else if await_p95 >= 8.0 || qd_p95 >= 4.0 || busy_p95 >= 70.0 {
            (
                SizingVerdictLevel::Watch,
                format!("Moderate storage load (p95 busy {busy_p95:.0}%, await {await_p95:.1} ms)"),
            )
        } else {
            (
                SizingVerdictLevel::Headroom,
                format!("Storage headroom healthy (p95 await {await_p95:.1} ms)"),
            )
        };
    StorageSizingSummary {
        verdict,
        busy_pct,
        await_ms,
        queue_depth,
        io_psi_full_pct,
        read_bps_p95,
        write_bps_p95,
        note,
    }
}

fn evaluate_gpu(buckets: &[RollupBucket], host: Option<&SizingHostMeta>) -> GpuSizingSummary {
    let util_vals: Vec<f32> = buckets.iter().filter_map(|b| b.gpu_util_pct_avg).collect();
    let vram_vals: Vec<f32> = buckets
        .iter()
        .filter_map(|b| {
            let used = b.gpu_vram_used_bytes_max?;
            let total = b
                .gpu_vram_total_bytes
                .or_else(|| host.and_then(|h| h.gpu_vram_total_bytes))?;
            (total > 0).then_some((used as f64 / total as f64 * 100.0) as f32)
        })
        .collect();
    let throttled_samples: u64 = buckets
        .iter()
        .map(|b| u64::from(b.gpu_throttled_samples))
        .sum();
    let total_samples: u64 = buckets
        .iter()
        .filter(|b| b.gpu_util_pct_avg.is_some() || b.gpu_vram_used_bytes_max.is_some())
        .map(|b| u64::from(b.sample_count.max(1)))
        .sum();
    let vram_total_bytes = host
        .and_then(|h| h.gpu_vram_total_bytes)
        .filter(|&b| b > 0)
        .or_else(|| buckets.iter().filter_map(|b| b.gpu_vram_total_bytes).max());

    if util_vals.is_empty() && vram_vals.is_empty() {
        return GpuSizingSummary {
            verdict: SizingVerdictLevel::InsufficientData,
            name: host.and_then(|h| h.gpu_name.clone()),
            vram_total_gib: vram_total_bytes.map(bytes_to_gib),
            utilization_pct: None,
            vram_used_pct: None,
            throttled_samples,
            total_samples: 0,
            note: String::from("No GPU samples recorded in this window"),
        };
    }
    let utilization_pct = compute_percentiles(&util_vals);
    let vram_used_pct = compute_percentiles(&vram_vals);
    let vram_p99 = vram_used_pct.map_or(0.0, |p| p.p99);
    let vram_p95 = vram_used_pct.map_or(0.0, |p| p.p95);
    let util_p95 = utilization_pct.map_or(0.0, |p| p.p95);
    let throttle_ratio = if total_samples > 0 {
        throttled_samples as f64 / total_samples as f64
    } else {
        0.0
    };

    let (verdict, note) = if vram_p99 >= 95.0 || throttle_ratio >= 0.10 {
        (
            SizingVerdictLevel::UpgradeRecommended,
            format!(
                "GPU pressure detected (p99 VRAM {vram_p99:.0}%, throttled {:.0}%)",
                throttle_ratio * 100.0
            ),
        )
    } else if vram_p95 >= 85.0 || util_p95 >= 90.0 {
        (
            SizingVerdictLevel::Watch,
            format!("High GPU utilization (p95 util {util_p95:.0}%, VRAM {vram_p95:.0}%)"),
        )
    } else {
        (
            SizingVerdictLevel::Headroom,
            format!("GPU headroom healthy (p95 VRAM {vram_p95:.0}%)"),
        )
    };
    GpuSizingSummary {
        verdict,
        name: host.and_then(|h| h.gpu_name.clone()),
        vram_total_gib: vram_total_bytes.map(bytes_to_gib),
        utilization_pct,
        vram_used_pct,
        throttled_samples,
        total_samples,
        note,
    }
}

/// Streaming per-cgroup summary accumulator shared by in-memory and SQLite query paths.
#[derive(Debug)]
pub struct CgroupSummaryBuilder {
    path: String,
    cpu_vals: Vec<f32>,
    psi_vals: Vec<f32>,
    mem_peak_bytes: u64,
    io_read_sum: u128,
    io_write_sum: u128,
    oom_kills_total: u64,
    buckets_seen: u32,
}

impl CgroupSummaryBuilder {
    /// Creates an empty builder for `path`.
    #[must_use]
    pub fn new(path: String) -> Self {
        Self {
            path,
            cpu_vals: Vec::new(),
            psi_vals: Vec::new(),
            mem_peak_bytes: 0,
            io_read_sum: 0,
            io_write_sum: 0,
            oom_kills_total: 0,
            buckets_seen: 0,
        }
    }

    /// Accumulates one rollup bucket observation for this cgroup.
    #[allow(clippy::too_many_arguments)] // REASON(2026-12-31): Flat scalar signature lets SQLite callers stream columns without allocating intermediate row structs.
    pub fn observe(
        &mut self,
        cpu_pct_avg: f32,
        mem_current_bytes_max: u64,
        mem_peak_bytes_max: Option<u64>,
        mem_psi_some_avg: Option<f32>,
        io_read_bps_avg: u64,
        io_write_bps_avg: u64,
        oom_kills_sum: u64,
    ) {
        self.cpu_vals.push(cpu_pct_avg);
        if let Some(psi) = mem_psi_some_avg {
            self.psi_vals.push(psi);
        }
        let mem_max =
            mem_peak_bytes_max.map_or(mem_current_bytes_max, |p| p.max(mem_current_bytes_max));
        self.mem_peak_bytes = self.mem_peak_bytes.max(mem_max);
        self.io_read_sum = self.io_read_sum.saturating_add(u128::from(io_read_bps_avg));
        self.io_write_sum = self
            .io_write_sum
            .saturating_add(u128::from(io_write_bps_avg));
        self.oom_kills_total = self.oom_kills_total.saturating_add(oom_kills_sum);
        self.buckets_seen = self.buckets_seen.saturating_add(1);
    }

    /// Finalizes accumulated observations into a summary, returning `None` if empty.
    #[must_use]
    pub fn finish(self) -> Option<CgroupSizingSummary> {
        if self.buckets_seen == 0 {
            return None;
        }
        let n = u128::from(self.buckets_seen);
        Some(CgroupSizingSummary {
            path: self.path,
            buckets_seen: self.buckets_seen,
            cpu_pct: compute_percentiles(&self.cpu_vals),
            memory_peak_gib: bytes_to_gib(self.mem_peak_bytes),
            mem_psi_some_pct: compute_percentiles(&self.psi_vals),
            io_read_bps_avg: u64::try_from(self.io_read_sum / n).unwrap_or(u64::MAX),
            io_write_bps_avg: u64::try_from(self.io_write_sum / n).unwrap_or(u64::MAX),
            oom_kills_total: self.oom_kills_total,
        })
    }
}

/// Orders cgroup summaries by OOM kills, p95 CPU, peak memory, then path, capping at [`MAX_REPORT_CGROUPS`].
pub fn sort_and_truncate_cgroups(cgroups: &mut Vec<CgroupSizingSummary>) {
    cgroups.sort_by(|a, b| {
        b.oom_kills_total
            .cmp(&a.oom_kills_total)
            .then_with(|| {
                let bp = b.cpu_pct.map_or(0.0, |p| p.p95);
                let ap = a.cpu_pct.map_or(0.0, |p| p.p95);
                bp.total_cmp(&ap)
            })
            .then_with(|| b.memory_peak_gib.total_cmp(&a.memory_peak_gib))
            .then_with(|| a.path.cmp(&b.path))
    });
    cgroups.truncate(MAX_REPORT_CGROUPS);
}

fn aggregate_cgroups(
    samples: &[CgroupRollupSample],
    filter: Option<&str>,
) -> Vec<CgroupSizingSummary> {
    let mut map: BTreeMap<&str, CgroupSummaryBuilder> = BTreeMap::new();
    for s in samples {
        if let Some(pat) = filter
            && !cgroup_matches_filter(&s.path, pat)
        {
            continue;
        }
        let acc = map
            .entry(s.path.as_ref())
            .or_insert_with(|| CgroupSummaryBuilder::new(s.path.as_ref().to_owned()));
        acc.observe(
            s.cpu_pct_avg,
            s.mem_current_bytes_max,
            s.mem_peak_bytes_max,
            s.mem_psi_some_avg,
            s.io_read_bps_avg,
            s.io_write_bps_avg,
            s.oom_kills_sum,
        );
    }
    let mut out: Vec<CgroupSizingSummary> = map
        .into_values()
        .filter_map(CgroupSummaryBuilder::finish)
        .collect();
    sort_and_truncate_cgroups(&mut out);
    out
}

/// Returns the deterministic synthetic raw dataset used by [`demo_sizing_report`].
#[must_use]
pub(crate) fn demo_sizing_dataset(
    scenario: SimScenario,
    window: SizingWindow,
) -> (
    SizingHostMeta,
    Vec<RollupBucket>,
    Vec<CgroupRollupSample>,
    Vec<RollupEvent>,
    u64,
    u64,
    RollupTier,
) {
    let now_ms = 1_765_320_119_000_u64;
    let (from_ms, to_ms) = window.resolve_bounds(now_ms);
    let tier = window.preferred_tier(now_ms);
    let count = match window {
        SizingWindow::Hours48 => 48_usize,
        SizingWindow::Days7 => 56_usize,
        SizingWindow::Days30 | SizingWindow::Custom { .. } => 60_usize,
    };
    let step_ms = to_ms.saturating_sub(from_ms).max(1) / (count.max(1) as u64);
    let (host, buckets, cgroups, events) = match scenario {
        SimScenario::MlDataloader => demo_ml_series(from_ms, step_ms, count),
        SimScenario::AgentsMemory => demo_macos_series(from_ms, step_ms, count),
        SimScenario::GamingStutter => demo_windows_series(from_ms, step_ms, count),
    };
    (host, buckets, cgroups, events, from_ms, to_ms, tier)
}

/// Builds a deterministic synthetic [`SizingReport`] for `--demo` CLI, TUI, and GUI flows.
#[must_use]
pub fn demo_sizing_report(
    scenario: SimScenario,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
) -> SizingReport {
    let (host, buckets, cgroups, events, from_ms, to_ms, tier) =
        demo_sizing_dataset(scenario, window);
    evaluate_sizing_report(SizingQueryInput {
        host: Some(&host),
        window,
        from_ms,
        to_ms,
        tier: Some(tier),
        cgroup_filter,
        buckets: &buckets,
        cgroups: &cgroups,
        precomputed_cgroups: None,
        events: &events,
        total_event_count: None,
    })
}

fn demo_ml_series(
    from_ms: u64,
    step_ms: u64,
    count: usize,
) -> (
    SizingHostMeta,
    Vec<RollupBucket>,
    Vec<CgroupRollupSample>,
    Vec<RollupEvent>,
) {
    let gib = 1_073_741_824_u64;
    let host = SizingHostMeta {
        host_id: String::from("linux-ml"),
        os_name: String::from("Linux"),
        cpu_model: String::from("AMD Ryzen 7 5800X3D"),
        logical_cores: 16,
        mem_total_bytes: 64 * gib,
        swap_total_bytes: 8 * gib,
        gpu_name: Some(String::from("Radeon RX 6800 XT")),
        gpu_vram_total_bytes: Some(16 * gib),
    };
    let mut buckets = Vec::with_capacity(count);
    let mut cgroups = Vec::with_capacity(count * 2);
    let ml_path: Arc<str> = Arc::from("/user.slice/user-1000.slice/ml-train.scope");
    let build_path: Arc<str> = Arc::from("/user.slice/user-1000.slice/app.slice/baro-build.scope");
    for i in 0..count {
        let ts_ms = from_ms.saturating_add(step_ms.saturating_mul(i as u64));
        let spike = i % 12 >= 10;
        let mem_gib = if spike { 58 } else { 42 };
        let swap_gib = if spike { 4 } else { 0 };
        buckets.push(RollupBucket {
            ts_ms,
            sample_count: 60,
            cpu_pct_avg: if spike { 82.0 } else { 48.0 },
            cpu_pct_max: if spike { 94.0 } else { 66.0 },
            cpu_psi_some_avg: Some(if spike { 22.0 } else { 2.5 }),
            cpu_psi_some_max: Some(if spike { 31.0 } else { 5.0 }),
            run_queue_avg: if spike { 14.0 } else { 4.0 },
            run_queue_max: if spike { 22 } else { 7 },
            mem_used_bytes_avg: mem_gib * gib,
            mem_used_bytes_max: (mem_gib + 2) * gib,
            mem_total_bytes: 64 * gib,
            swap_used_bytes_avg: swap_gib * gib,
            swap_used_bytes_max: (swap_gib + 1) * gib,
            swap_total_bytes: 8 * gib,
            mem_psi_some_avg: Some(if spike { 11.0 } else { 0.4 }),
            mem_psi_full_avg: Some(if spike { 6.0 } else { 0.0 }),
            swap_in_pg_s_avg: Some(if spike { 3.0 } else { 0.0 }),
            swap_out_pg_s_avg: Some(if spike { 14.0 } else { 0.0 }),
            majflt_s_avg: Some(if spike { 22.0 } else { 1.0 }),
            oom_kills_sum: u64::from(i == count.saturating_sub(3)),
            disk_read_bps_avg: if spike { 1_800_000_000 } else { 420_000_000 },
            disk_write_bps_avg: if spike { 320_000_000 } else { 88_000_000 },
            disk_busy_pct_avg: if spike { 93.0 } else { 24.0 },
            disk_await_ms_avg: if spike { 24.5 } else { 1.4 },
            disk_qdepth_avg: Some(if spike { 12.6 } else { 0.8 }),
            io_psi_full_avg: Some(if spike { 7.5 } else { 0.1 }),
            gpu_util_pct_avg: Some(if spike { 92.0 } else { 64.0 }),
            gpu_vram_used_bytes_max: Some(if spike { 15 * gib } else { 11 * gib }),
            gpu_vram_total_bytes: Some(16 * gib),
            gpu_throttled_samples: u32::from(spike),
        });
        cgroups.push(CgroupRollupSample {
            ts_ms,
            path: Arc::clone(&ml_path),
            sample_count: 60,
            cpu_pct_avg: if spike { 620.0 } else { 310.0 },
            cpu_pct_max: if spike { 740.0 } else { 420.0 },
            mem_current_bytes_max: if spike { 36 * gib } else { 24 * gib },
            mem_peak_bytes_max: Some(if spike { 40 * gib } else { 28 * gib }),
            mem_psi_some_avg: Some(if spike { 9.5 } else { 0.3 }),
            io_read_bps_avg: if spike { 1_400_000_000 } else { 360_000_000 },
            io_write_bps_avg: 64_000_000,
            oom_kills_sum: u64::from(i == count.saturating_sub(3)),
        });
        cgroups.push(CgroupRollupSample {
            ts_ms,
            path: Arc::clone(&build_path),
            sample_count: 60,
            cpu_pct_avg: 120.0,
            cpu_pct_max: 240.0,
            mem_current_bytes_max: 6 * gib,
            mem_peak_bytes_max: Some(8 * gib),
            mem_psi_some_avg: Some(0.1),
            io_read_bps_avg: 40_000_000,
            io_write_bps_avg: 25_000_000,
            oom_kills_sum: 0,
        });
    }
    let event_ts = from_ms.saturating_add(step_ms.saturating_mul(count.saturating_sub(3) as u64));
    let events = vec![RollupEvent {
        ts_ms: event_ts,
        kind: String::from("oom_kill"),
        severity: String::from("stalled"),
        cgroup_path: Some(String::from("/user.slice/user-1000.slice/ml-train.scope")),
        detail: String::from("1 OOM kill in cgroup ml-train.scope"),
    }];
    (host, buckets, cgroups, events)
}

fn demo_macos_series(
    from_ms: u64,
    step_ms: u64,
    count: usize,
) -> (
    SizingHostMeta,
    Vec<RollupBucket>,
    Vec<CgroupRollupSample>,
    Vec<RollupEvent>,
) {
    let gib = 1_073_741_824_u64;
    let host = SizingHostMeta {
        host_id: String::from("mbp-m4"),
        os_name: String::from("macOS"),
        cpu_model: String::from("Apple M4 Pro"),
        logical_cores: 14,
        mem_total_bytes: 48 * gib,
        swap_total_bytes: 4 * gib,
        gpu_name: Some(String::from("Apple M4 Pro GPU")),
        gpu_vram_total_bytes: None,
    };
    let buckets = (0..count)
        .map(|i| RollupBucket {
            ts_ms: from_ms.saturating_add(step_ms.saturating_mul(i as u64)),
            sample_count: 60,
            cpu_pct_avg: 24.0 + (i % 5) as f32 * 4.0,
            cpu_pct_max: 52.0,
            cpu_psi_some_avg: None,
            cpu_psi_some_max: None,
            run_queue_avg: 2.0,
            run_queue_max: 5,
            mem_used_bytes_avg: 28 * gib,
            mem_used_bytes_max: 31 * gib,
            mem_total_bytes: 48 * gib,
            swap_used_bytes_avg: 0,
            swap_used_bytes_max: 0,
            swap_total_bytes: 4 * gib,
            mem_psi_some_avg: None,
            mem_psi_full_avg: None,
            swap_in_pg_s_avg: None,
            swap_out_pg_s_avg: None,
            majflt_s_avg: None,
            oom_kills_sum: 0,
            disk_read_bps_avg: 120_000_000,
            disk_write_bps_avg: 60_000_000,
            disk_busy_pct_avg: 12.0,
            disk_await_ms_avg: 0.6,
            disk_qdepth_avg: None,
            io_psi_full_avg: None,
            gpu_util_pct_avg: Some(18.0),
            gpu_vram_used_bytes_max: None,
            gpu_vram_total_bytes: None,
            gpu_throttled_samples: 0,
        })
        .collect();
    (host, buckets, Vec::new(), Vec::new())
}

fn demo_windows_series(
    from_ms: u64,
    step_ms: u64,
    count: usize,
) -> (
    SizingHostMeta,
    Vec<RollupBucket>,
    Vec<CgroupRollupSample>,
    Vec<RollupEvent>,
) {
    let gib = 1_073_741_824_u64;
    let host = SizingHostMeta {
        host_id: String::from("win-gaming"),
        os_name: String::from("Windows"),
        cpu_model: String::from("AMD Ryzen 7 9800X3D"),
        logical_cores: 16,
        mem_total_bytes: 32 * gib,
        swap_total_bytes: 8 * gib,
        gpu_name: Some(String::from("RTX 4080")),
        gpu_vram_total_bytes: Some(16 * gib),
    };
    let buckets = (0..count)
        .map(|i| RollupBucket {
            ts_ms: from_ms.saturating_add(step_ms.saturating_mul(i as u64)),
            sample_count: 60,
            cpu_pct_avg: 44.0,
            cpu_pct_max: 76.0,
            cpu_psi_some_avg: None,
            cpu_psi_some_max: None,
            run_queue_avg: 3.5,
            run_queue_max: 9,
            mem_used_bytes_avg: 18 * gib,
            mem_used_bytes_max: 22 * gib,
            mem_total_bytes: 32 * gib,
            swap_used_bytes_avg: 0,
            swap_used_bytes_max: 0,
            swap_total_bytes: 8 * gib,
            mem_psi_some_avg: None,
            mem_psi_full_avg: None,
            swap_in_pg_s_avg: None,
            swap_out_pg_s_avg: None,
            majflt_s_avg: None,
            oom_kills_sum: 0,
            disk_read_bps_avg: 280_000_000,
            disk_write_bps_avg: 40_000_000,
            disk_busy_pct_avg: 22.0,
            disk_await_ms_avg: 1.8,
            disk_qdepth_avg: None,
            io_psi_full_avg: None,
            gpu_util_pct_avg: Some(92.0),
            gpu_vram_used_bytes_max: Some(14 * gib),
            gpu_vram_total_bytes: Some(16 * gib),
            gpu_throttled_samples: 0,
        })
        .collect();
    (host, buckets, Vec::new(), Vec::new())
}

/// Shared asynchronous loading state for TUI and GUI Hardware Sizing views.
#[derive(Debug, Clone)]
pub struct SizingLoadState {
    pub window: SizingWindow,
    pub report: Option<SizingReport>,
    pub error: Option<String>,
    pub loading: bool,
    generation: u64,
}

impl Default for SizingLoadState {
    fn default() -> Self {
        Self {
            window: SizingWindow::Days7,
            report: None,
            error: None,
            loading: false,
            generation: 0,
        }
    }
}

impl SizingLoadState {
    /// Populates `window` synchronously using deterministic demo data.
    pub fn show_demo(&mut self, scenario: SimScenario, window: SizingWindow) {
        self.window = window;
        self.generation = self.generation.saturating_add(1);
        self.loading = false;
        self.error = None;
        self.report = Some(demo_sizing_report(scenario, window, None));
    }

    /// Marks a live query in flight for `window` and returns its generation token.
    pub fn begin_live_load(&mut self, window: SizingWindow) -> u64 {
        self.window = window;
        self.generation = self.generation.saturating_add(1);
        self.loading = true;
        self.error = None;
        self.generation
    }

    /// Applies an asynchronous query result when `result_generation` matches the latest request.
    pub fn apply_result(
        &mut self,
        result_generation: u64,
        result: Result<SizingReport, String>,
    ) -> bool {
        if result_generation != self.generation {
            return false;
        }
        self.loading = false;
        match result {
            Ok(next) => {
                self.error = None;
                self.report = Some(next);
            }
            Err(err) => {
                self.error = Some(err);
            }
        }
        true
    }
}

/// Renders a calm, sentence-case plain-text summary of a [`SizingReport`].
#[must_use]
pub fn format_sizing_report_text(report: &SizingReport) -> String {
    let mut out = String::new();
    let host_label = report
        .host
        .as_ref()
        .map_or("local host", |h| h.host_id.as_str());
    let tier_label = report.tier.map_or("none", RollupTier::as_str);
    let _ = writeln!(
        out,
        "Hardware sizing · {host_label} · {} · {}",
        report.window_label,
        report.overall.label()
    );
    let event_word = if report.event_count == 1 {
        "event"
    } else {
        "events"
    };
    let _ = writeln!(
        out,
        "Window {}..{} ms · tier {tier_label} · {} buckets · {} {event_word}",
        report.from_ms, report.to_ms, report.bucket_count, report.event_count
    );
    if let Some(ref filter) = report.cgroup_filter {
        let _ = writeln!(out, "Cgroup filter: {filter}");
    }
    out.push('\n');
    for finding in &report.findings {
        let _ = writeln!(
            out,
            "{:<8}  {:<20}  {}",
            finding.subsystem,
            finding.verdict.label(),
            finding.summary
        );
    }
    if !report.top_cgroups.is_empty() {
        out.push_str("\nTop cgroups\n");
        for cg in &report.top_cgroups {
            let cpu_p95 = cg.cpu_pct.map_or(0.0, |p| p.p95);
            let _ = writeln!(
                out,
                "  {}  p95 CPU {cpu_p95:.0}%  peak {:.1} GiB  OOM {}",
                cg.path, cg.memory_peak_gib, cg.oom_kills_total
            );
        }
    }
    if !report.events.is_empty() {
        out.push_str("\nRecent events\n");
        for ev in report.events.iter().take(10) {
            let _ = writeln!(
                out,
                "  {} ({})  {}  {}",
                format_utc_timestamp_ms(ev.ts_ms),
                ev.ts_ms,
                ev.kind,
                ev.detail
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_handle_empty_nan_and_nearest_rank() {
        assert_eq!(compute_percentiles(&[]), None);
        assert_eq!(compute_percentiles(&[f32::NAN, f32::INFINITY]), None);
        let vals: Vec<f32> = (1..=100).map(|n| n as f32).collect();
        let p = compute_percentiles(&vals).expect("percentiles");
        assert!((p.p50 - 50.0).abs() < 0.01);
        assert!((p.p95 - 95.0).abs() < 0.01);
        assert!((p.p99 - 99.0).abs() < 0.01);
        assert!((p.max - 100.0).abs() < 0.01);
    }

    #[test]
    fn empty_buckets_report_insufficient_data() {
        let report = evaluate_sizing_report(SizingQueryInput {
            host: None,
            window: SizingWindow::Days7,
            from_ms: 0,
            to_ms: 1_000,
            tier: None,
            cgroup_filter: None,
            buckets: &[],
            cgroups: &[],
            precomputed_cgroups: None,
            events: &[],
            total_event_count: None,
        });
        assert_eq!(report.overall, SizingVerdictLevel::InsufficientData);
        assert_eq!(report.bucket_count, 0);
        assert!(report.cpu.utilization_pct.is_none());
        assert!(report.memory.swap_out_pg_s.is_none());
    }

    #[test]
    fn demo_scenarios_reflect_platform_capabilities_and_cgroup_filter() {
        let ml = demo_sizing_report(SimScenario::MlDataloader, SizingWindow::Days30, None);
        assert_eq!(ml.schema, SIZING_SCHEMA_VERSION);
        assert_eq!(ml.overall, SizingVerdictLevel::UpgradeRecommended);
        assert_eq!(ml.memory.suggested_ram_gib, Some(128));
        assert!(ml.storage.queue_depth.is_some());
        assert_eq!(ml.top_cgroups.len(), 2);

        let filtered = demo_sizing_report(
            SimScenario::MlDataloader,
            SizingWindow::Days30,
            Some("*baro-build*"),
        );
        assert_eq!(filtered.top_cgroups.len(), 1);
        assert!(
            filtered
                .top_cgroups
                .first()
                .is_some_and(|c| c.path.contains("baro-build.scope"))
        );
        assert_eq!(filtered.event_count, 0);

        let mac = demo_sizing_report(SimScenario::AgentsMemory, SizingWindow::Days7, None);
        assert!(mac.memory.psi_some_pct.is_none());
        assert!(mac.memory.swap_out_pg_s.is_none());
        assert!(mac.storage.queue_depth.is_none());
        assert_eq!(mac.top_cgroups, [] as [CgroupSizingSummary; 0]);

        let win = demo_sizing_report(SimScenario::GamingStutter, SizingWindow::Days7, None);
        assert!(win.storage.queue_depth.is_none());
        assert_eq!(win.gpu.verdict, SizingVerdictLevel::Watch);
        assert_eq!(win.top_cgroups, [] as [CgroupSizingSummary; 0]);
    }
}
