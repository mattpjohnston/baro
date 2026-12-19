//! Same-host changes between two retained samples, using the Default lens.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::history::HistoryStore;
use crate::lens::{evaluate, evaluate_subsystems};
use crate::types::{Bytes, HealthState, HostId, Lens, Pid, SystemSnapshot, format_rate};
use crate::workloads::{WorkloadGroup, group_workloads};

const LINE_WIDTH: usize = 54;
const LABEL_WIDTH: usize = 18;

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub host: HostId,
    pub before_ms: u64,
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
    pub workloads: Vec<WorkloadDelta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadDelta {
    pub id: String,
    pub label: String,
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

#[must_use]
pub fn preceding_healthy(history: &HistoryStore, at: usize) -> Option<usize> {
    let target = history.get(at)?;
    (0..at).rev().find(|&index| {
        history.get(index).is_some_and(|sample| {
            sample.host.id == target.host.id && !evaluate_subsystems(sample).has_non_healthy()
        })
    })
}

#[must_use]
pub fn peak_pair(history: &HistoryStore) -> Option<(usize, usize)> {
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
    let partial = partial_processes(before) || partial_processes(after);
    Some(Comparison {
        host: before.host.id.clone(),
        before_ms: before.timestamp_ms,
        after_ms: after.timestamp_ms,
        before_health: start.health,
        after_health: end.health,
        before_reason: start.anomaly.map(|a| a.title),
        after_reason: end.anomaly.map(|a| a.title),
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
            id: group.id,
            label: group.label,
            change,
        });
    }
    if !partial {
        changes.extend(prior.into_values().map(|group| WorkloadDelta {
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
                if text.len() + 2 + field.len() > LINE_WIDTH - LABEL_WIDTH - 2 {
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
                "CPU {:+.1} pp  RAM {:+.1} pp  Mem pressure {:+.1} pp",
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
        if let Some(delta) = self.frame_time_delta_ms {
            lines.push(format!("Frame time {} ms", signed(delta)));
        }
        if self.partial {
            lines.push(String::from("Partial process data. Same members only."));
        } else if self.workloads.is_empty() {
            lines.push(String::from("No workload usage changes observed."));
        }
        for group in self.workloads.iter().take(limit) {
            lines.push(format!(
                "{}  {}",
                compact(&group.label, LABEL_WIDTH),
                group.change.summary()
            ));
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
