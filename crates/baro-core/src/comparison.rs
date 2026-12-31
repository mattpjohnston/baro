//! Same-host changes between two retained samples, using the Default lens.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::history::HistoryStore;
use crate::lens::{evaluate, evaluate_subsystems};
use crate::types::{
    Bytes, HealthState, HostId, Lens, NetworkMetrics, Pid, SystemSnapshot, format_rate,
};
use crate::workloads::{WorkloadGroup, group_workloads};

const LINE_WIDTH: usize = 54;
const MIN_LABEL_WIDTH: usize = 18;

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub host: HostId,
    pub before_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_period: Option<BaselinePeriod>,
    pub after_ms: u64,
    pub before_health: HealthState,
    pub after_health: HealthState,
    pub before_reason: Option<String>,
    pub after_reason: Option<String>,
    pub partial: bool,
    pub cpu_delta_pp: f32,
    pub memory_delta_pp: f32,
    pub memory_pressure_delta_pp: f32,
    pub storage_busy_delta_pp: f32,
    pub storage_await_delta_ms: f32,
    pub max_gpu_busy_delta_pp: Option<f32>,
    pub frame_time_delta_ms: Option<f32>,
    pub network_before: NetworkMetrics,
    pub network_after: NetworkMetrics,
    pub workloads: Vec<WorkloadDelta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadDelta {
    pub id: String,
    pub label: String,
    pub display_name: String,
    #[serde(flatten)]
    pub change: Change,
}

/// Seeing a group in only one sample does not establish when it started or exited.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    Both {
        cpu_delta_pp: f32,
        rss_delta_bytes: i128,
        vram_delta_bytes: i128,
        io_delta_bytes_per_sec: i128,
    },
    BeforeOnly(Usage),
    AfterOnly(Usage),
}

#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    pub cpu_pct: f32,
    pub rss_bytes: u64,
    pub vram_bytes: u64,
    pub io_bytes_per_sec: u64,
}

impl From<&WorkloadGroup> for Usage {
    fn from(group: &WorkloadGroup) -> Self {
        Self {
            cpu_pct: group.cpu_pct.value(),
            rss_bytes: group.rss.as_u64(),
            vram_bytes: group.vram.as_u64(),
            io_bytes_per_sec: group.io_bytes_per_sec,
        }
    }
}

const BASELINE_WINDOW_MS: u64 = 30_000;
const BASELINE_MIN_SAMPLES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BaselinePeriod {
    pub first_ms: u64,
    pub last_ms: u64,
    pub sample_count: usize,
    pub short_history: bool,
}

impl BaselinePeriod {
    #[must_use]
    pub fn label(self) -> String {
        let duration = self.last_ms.saturating_sub(self.first_ms) as f64 / 1_000.0;
        if self.short_history {
            format!(
                "Short baseline · latest of {} samples / {duration:.1}s",
                self.sample_count
            )
        } else {
            format!(
                "Baseline period · {} samples / {duration:.1}s",
                self.sample_count
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaselineSelection {
    pub index: usize,
    pub period: BaselinePeriod,
}

#[derive(Clone, Copy)]
struct BaselineObs<'a> {
    timestamp_ms: u64,
    host_id: &'a HostId,
    worst_health: HealthState,
    readings: [Option<f32>; 7],
}

impl<'a> BaselineObs<'a> {
    fn from_snapshot(sample: &'a SystemSnapshot) -> Self {
        Self {
            timestamp_ms: sample.timestamp_ms,
            host_id: &sample.host.id,
            worst_health: evaluate_subsystems(sample).worst(),
            readings: baseline_readings_parts(
                &sample.cpu,
                &sample.memory,
                &sample.storage,
                &sample.gpus,
                sample.frame.as_ref(),
            ),
        }
    }

    fn from_frame(frame: crate::history::HistoryFrameRef<'a>) -> Self {
        Self {
            timestamp_ms: frame.timestamp_ms(),
            host_id: frame.host_id(),
            worst_health: frame.default_health(),
            readings: baseline_readings_parts(
                frame.cpu(),
                frame.memory(),
                frame.storage(),
                frame.gpus(),
                frame.frame(),
            ),
        }
    }
}

#[must_use]
pub fn preceding_healthy(history: &HistoryStore, at: usize) -> Option<BaselineSelection> {
    preceding_healthy_by(
        |index| history.frame(index).map(BaselineObs::from_frame),
        at,
    )
}

#[must_use]
pub(crate) fn preceding_healthy_snapshots(
    ordered: &[&SystemSnapshot],
    at: usize,
) -> Option<BaselineSelection> {
    preceding_healthy_by(
        |index| ordered.get(index).copied().map(BaselineObs::from_snapshot),
        at,
    )
}

fn preceding_healthy_by<'a>(
    get: impl Fn(usize) -> Option<BaselineObs<'a>>,
    at: usize,
) -> Option<BaselineSelection> {
    let target = get(at)?;
    let threshold = if target.worst_health >= HealthState::Pressured {
        HealthState::Notice
    } else {
        HealthState::Healthy
    };
    let eligible = |sample: BaselineObs<'a>| {
        sample.host_id == target.host_id && sample.worst_health <= threshold
    };
    let last = (0..at)
        .rev()
        .find(|&index| get(index).is_some_and(eligible))?;
    let last_ms = get(last)?.timestamp_ms;

    // Use observed cadence to recognize gaps even when the sampling interval is configurable.
    let mut intervals: Vec<_> = (1.max(last.saturating_sub(29))..=last)
        .filter_map(|i| {
            let a = get(i - 1)?;
            let b = get(i)?;
            (a.host_id == target.host_id && a.host_id == b.host_id)
                .then_some(b.timestamp_ms.saturating_sub(a.timestamp_ms))
        })
        .collect();
    intervals.sort_unstable();
    let max_gap = intervals
        .get(intervals.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(1_000)
        .saturating_mul(3);
    let mut first = last;
    while first > 0 {
        let Some((previous, next)) = get(first - 1).zip(get(first)) else {
            break;
        };
        if !eligible(previous)
            || last_ms.saturating_sub(previous.timestamp_ms) > BASELINE_WINDOW_MS
            || next.timestamp_ms.saturating_sub(previous.timestamp_ms) > max_gap
        {
            break;
        }
        first -= 1;
    }
    let sample_count = last - first + 1;
    let short_history = sample_count < BASELINE_MIN_SAMPLES;
    let index = if short_history {
        last
    } else {
        representative_sample(&get, first, last)?
    };
    Some(BaselineSelection {
        index,
        period: BaselinePeriod {
            first_ms: get(first)?.timestamp_ms,
            last_ms,
            sample_count,
            short_history,
        },
    })
}

fn baseline_readings_parts(
    cpu: &crate::types::CpuMetrics,
    memory: &crate::types::MemoryMetrics,
    storage: &crate::types::StorageMetrics,
    gpus: &[crate::types::GpuMetrics],
    frame: Option<&crate::types::FrameMetrics>,
) -> [Option<f32>; 7] {
    [
        Some(cpu.total_pct.value() / 100.0),
        Some(memory.used_pct.value() / 100.0),
        Some(memory.pressure_pct.value() / 100.0),
        Some(storage.busy_pct.value() / 100.0),
        Some((storage.await_ms.value() / 20.0).min(1.0)),
        gpus.iter()
            .map(|gpu| gpu.busy_pct.value() / 100.0)
            .max_by(f32::total_cmp),
        frame.map(|frame| (frame.frametime_ms.value() / 100.0).min(1.0)),
    ]
}

fn representative_sample<'a>(
    get: &impl Fn(usize) -> Option<BaselineObs<'a>>,
    first: usize,
    last: usize,
) -> Option<usize> {
    let observations: Vec<_> = (first..=last)
        .filter_map(|index| get(index).map(|sample| (index, sample.readings)))
        .collect();
    // Choose a real frame nearest to per-resource medians, so replay preserves coherent counters.
    let medians: [Option<f32>; 7] = std::array::from_fn(|metric| {
        let mut values: Vec<_> = observations
            .iter()
            .filter_map(|(_, readings)| readings.get(metric).copied().flatten())
            .collect();
        values.sort_by(f32::total_cmp);
        if values.len() * 2 < observations.len() {
            return None;
        }
        let lower = values.get(values.len().saturating_sub(1) / 2)?;
        let upper = values.get(values.len() / 2)?;
        Some(f32::midpoint(*lower, *upper))
    });
    observations
        .iter()
        .map(|(index, readings)| {
            let distance = readings
                .iter()
                .zip(medians)
                .map(|(reading, median)| match (reading, median) {
                    (Some(value), Some(median)) => (value - median).abs(),
                    (None, None) => 0.0,
                    _ => 1.0,
                })
                .sum::<f32>();
            (*index, distance)
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(index, _)| index)
}

#[must_use]
pub fn peak_pair(history: &HistoryStore) -> Option<(BaselineSelection, usize)> {
    let peak = history.find_peak_spike_index()?;
    Some((preceding_healthy(history, peak)?, peak))
}

#[must_use]
pub fn partial_processes(sample: &SystemSnapshot) -> bool {
    sample.compacted_omitted_procs > 0 || sample.processes.is_empty()
}

#[must_use]
pub fn compare(before: &SystemSnapshot, after: &SystemSnapshot) -> Option<Comparison> {
    if before.host.id != after.host.id || before.timestamp_ms >= after.timestamp_ms {
        return None;
    }
    let start = evaluate(before, Lens::General);
    let end = evaluate(after, Lens::General);
    let max_busy = |sample: &SystemSnapshot| {
        sample
            .gpus
            .iter()
            .map(|gpu| gpu.busy_pct.value())
            .max_by(f32::total_cmp)
    };
    let banner_reason = |view: &crate::lens::EvaluatedView| {
        let banner = crate::explain::banner_verdict(view);
        (banner.state != HealthState::Healthy).then(|| banner.title.to_owned())
    };
    let partial = partial_processes(before) || partial_processes(after);
    Some(Comparison {
        host: before.host.id.clone(),
        before_ms: before.timestamp_ms,
        baseline_period: None,
        after_ms: after.timestamp_ms,
        before_health: start.health,
        after_health: end.health,
        before_reason: banner_reason(&start),
        after_reason: banner_reason(&end),
        partial,
        cpu_delta_pp: after.cpu.total_pct.value() - before.cpu.total_pct.value(),
        memory_delta_pp: after.memory.used_pct.value() - before.memory.used_pct.value(),
        memory_pressure_delta_pp: after.memory.pressure_pct.value()
            - before.memory.pressure_pct.value(),
        storage_busy_delta_pp: after.storage.busy_pct.value() - before.storage.busy_pct.value(),
        storage_await_delta_ms: after.storage.await_ms.value() - before.storage.await_ms.value(),
        max_gpu_busy_delta_pp: max_busy(after)
            .zip(max_busy(before))
            .map(|(after, before)| after - before),
        frame_time_delta_ms: before
            .frame
            .as_ref()
            .zip(after.frame.as_ref())
            .filter(|(a, b)| !a.target_name.is_empty() && a.target_name == b.target_name)
            .map(|(a, b)| b.frametime_ms.value() - a.frametime_ms.value()),
        network_before: before.network.clone(),
        network_after: after.network.clone(),
        workloads: workload_changes(before, after, partial),
    })
}

fn workload_changes(
    before: &SystemSnapshot,
    after: &SystemSnapshot,
    partial: bool,
) -> Vec<WorkloadDelta> {
    let groups = group_workloads(&before.processes);
    let mut prior: BTreeMap<_, _> = groups.iter().map(|g| (g.id.as_str(), g)).collect();
    let mut changes = Vec::new();
    for group in group_workloads(&after.processes) {
        let change = if let Some(old) = prior.remove(group.id.as_str()) {
            // A missing child in a compacted group can look like a real fall in usage.
            if partial && members(old) != members(&group) {
                continue;
            }
            let delta = Change::Both {
                cpu_delta_pp: group.cpu_pct.value() - old.cpu_pct.value(),
                rss_delta_bytes: i128::from(group.rss.as_u64()) - i128::from(old.rss.as_u64()),
                vram_delta_bytes: i128::from(group.vram.as_u64()) - i128::from(old.vram.as_u64()),
                io_delta_bytes_per_sec: i128::from(group.io_bytes_per_sec)
                    - i128::from(old.io_bytes_per_sec),
            };
            if delta.score() == 0.0 {
                continue;
            }
            delta
        } else if partial {
            continue;
        } else {
            Change::AfterOnly(Usage::from(&group))
        };
        changes.push(WorkloadDelta {
            display_name: group.display_name(),
            id: group.id,
            label: group.label,
            change,
        });
    }
    if !partial {
        changes.extend(prior.into_values().map(|group| WorkloadDelta {
            display_name: group.display_name(),
            id: group.id.clone(),
            label: group.label.clone(),
            change: Change::BeforeOnly(Usage::from(group)),
        }));
    }
    changes.sort_by(|a, b| {
        b.change
            .score()
            .total_cmp(&a.change.score())
            .then_with(|| a.id.cmp(&b.id))
    });
    changes
}

fn members(group: &WorkloadGroup) -> BTreeSet<(Pid, &str)> {
    group
        .members
        .iter()
        .map(|m| (m.pid, m.name.as_ref()))
        .collect()
}

#[derive(Clone, Copy)]
enum Reading {
    Cpu(f32),
    Rss(i128),
    Vram(i128),
    Io(i128),
}

impl Reading {
    // Compare magnitude in cores, GiB and hundreds of MiB/s. Rank both rises and falls.
    fn score(self) -> f64 {
        match self {
            Self::Cpu(cpu) => f64::from(cpu.abs()) / 100.0,
            Self::Rss(n) | Self::Vram(n) => n.unsigned_abs() as f64 / 1_073_741_824.0,
            Self::Io(n) => n.unsigned_abs() as f64 / 104_857_600.0,
        }
    }

    fn display(self, delta: bool) -> String {
        let (name, value) = match self {
            Self::Cpu(cpu) => {
                let n = signed(cpu);
                return if delta {
                    format!("CPU {n} pp")
                } else {
                    format!("CPU {}%", n.trim_start_matches('+'))
                };
            }
            Self::Rss(n) => ("RSS", n),
            Self::Vram(n) => ("VRAM", n),
            Self::Io(n) => ("I/O", n),
        };
        let bytes = value.unsigned_abs() as u64;
        let size = if matches!(self, Self::Io(_)) {
            format_rate(bytes)
        } else {
            Bytes(bytes).format_compact()
        };
        let sign = if !delta {
            ""
        } else if value < 0 {
            "-"
        } else {
            "+"
        };
        format!("{name} {sign}{size}")
    }
}

impl Change {
    fn readings(&self) -> [Reading; 4] {
        let (cpu, rss, vram, io) = match self {
            Self::Both {
                cpu_delta_pp,
                rss_delta_bytes,
                vram_delta_bytes,
                io_delta_bytes_per_sec,
            } => (
                *cpu_delta_pp,
                *rss_delta_bytes,
                *vram_delta_bytes,
                *io_delta_bytes_per_sec,
            ),
            Self::BeforeOnly(u) | Self::AfterOnly(u) => (
                u.cpu_pct,
                u.rss_bytes.into(),
                u.vram_bytes.into(),
                u.io_bytes_per_sec.into(),
            ),
        };
        [
            Reading::Cpu(cpu),
            Reading::Rss(rss),
            Reading::Vram(vram),
            Reading::Io(io),
        ]
    }

    fn score(&self) -> f64 {
        self.readings()
            .into_iter()
            .map(Reading::score)
            .fold(0.0, f64::max)
    }

    fn summary(&self) -> String {
        let mut readings = self.readings();
        readings.sort_by(|a, b| b.score().total_cmp(&a.score()));
        let mut text = match self {
            Self::BeforeOnly(_) => String::from("Before only"),
            Self::AfterOnly(_) => String::from("After only"),
            Self::Both { .. } => String::new(),
        };
        for reading in readings {
            if reading.score() == 0.0 {
                break;
            }
            let field = reading.display(matches!(self, Self::Both { .. }));
            if !text.is_empty() {
                if text.len() + 2 + field.len() > LINE_WIDTH - MIN_LABEL_WIDTH - 2 {
                    break;
                }
                text.push_str("  ");
            }
            text.push_str(&field);
        }
        text
    }
}

fn signed(value: f32) -> String {
    if value.abs() >= 100_000.0 || (value.abs() > 0.0 && value.abs() < 0.05) {
        format!("{value:+.1e}")
    } else {
        format!("{value:+.1}")
    }
}

impl Comparison {
    #[must_use]
    pub fn with_baseline_period(mut self, period: Option<BaselinePeriod>) -> Self {
        self.baseline_period = period.filter(|period| {
            period.first_ms <= self.before_ms
                && self.before_ms <= period.last_ms
                && period.last_ms < self.after_ms
        });
        self
    }

    #[must_use]
    pub fn lines(&self, limit: usize) -> Vec<String> {
        let before = self.before_health.label();
        let after = self.after_health.label();
        let health = match (&self.before_reason, &self.after_reason) {
            (_, Some(reason)) => format!(
                "{before} -> {after}  {}",
                reason.trim_end_matches(" detected")
            ),
            (Some(reason), None) => format!(
                "{before}  {} -> {after}",
                reason.trim_end_matches(" detected")
            ),
            _ => format!("{before} -> {after}"),
        };
        let mut lines = vec![
            format!(
                "{} -> {} ms (+{:.3} s)",
                self.before_ms,
                self.after_ms,
                self.after_ms.saturating_sub(self.before_ms) as f64 / 1000.0
            ),
            health,
            format!(
                "CPU {:+.1} pp  RAM {:+.1} pp  Mem score {:+.1} pts",
                self.cpu_delta_pp, self.memory_delta_pp, self.memory_pressure_delta_pp
            ),
            format!(
                "Storage {:+.1} pp  Wait {} ms  GPU max {}",
                self.storage_busy_delta_pp,
                signed(self.storage_await_delta_ms),
                self.max_gpu_busy_delta_pp
                    .map_or_else(|| String::from("n/a"), |d| format!("{d:+.1} pp"))
            ),
        ];
        if let Some(period) = self.baseline_period {
            lines.insert(2, period.label());
        }
        if self.network_before.drops_per_sec != 0
            || self.network_after.drops_per_sec != 0
            || self.network_before.errs_per_sec != 0
            || self.network_after.errs_per_sec != 0
        {
            lines.push(format!(
                "Drops/s {} -> {}  Net errors/s {} -> {}",
                self.network_before.drops_per_sec,
                self.network_after.drops_per_sec,
                self.network_before.errs_per_sec,
                self.network_after.errs_per_sec,
            ));
        }
        if let Some(delta) = self.frame_time_delta_ms {
            lines.push(format!("Frame time {} ms", signed(delta)));
        }
        if self.partial {
            lines.push(String::from("Partial process data. Same members only."));
        } else if self.workloads.is_empty() {
            lines.push(String::from("No workload usage changes observed."));
        }
        for group in self.workloads.iter().take(limit) {
            let summary = group.change.summary();
            let available = LINE_WIDTH.saturating_sub(summary.len() + 2);
            let mut name = compact(&group.display_name, available);
            if name.len() < group.display_name.len() {
                name = compact(&name, available.saturating_sub(2));
                name.push('…');
            }
            lines.push(format!("{name}  {summary}"));
        }
        lines.into_iter().map(|s| compact(&s, LINE_WIDTH)).collect()
    }
}

// Allow two terminal cells for non-ASCII names without a renderer dependency.
fn compact(text: &str, mut cells: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        let ch = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        let width = if ch.is_ascii() { 1 } else { 2 };
        if width > cells {
            break;
        }
        cells -= width;
        out.push(ch);
    }
    out
}
