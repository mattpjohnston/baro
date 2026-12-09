use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::types::{AttentionBucket, Bytes, Pid, ProcessSample};

/// Individual process entry displayed inside a [`WorkloadGroup`] inspector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: Pid,
    pub name: String,
    pub cmdline: String,
    pub cpu_pct: f32,
    pub rss: Bytes,
}

/// Collapsed workload tree grouping related processes by Rex block, root tree, or cwd.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadGroup {
    pub id: String,
    pub label: String,
    pub directory: String,
    pub rex_block: Option<String>,
    pub proc_count: usize,
    pub cpu_pct: f32,
    pub rss: Bytes,
    pub vram: Bytes,
    pub io_bytes_per_sec: u64,
    pub members: Vec<ProcessEntry>,
}

/// Workload paired with its stabilized Rex-style attention bucket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StabilizedWorkload {
    pub group: WorkloadGroup,
    pub bucket: AttentionBucket,
}

#[derive(Debug, Clone, Copy)]
struct BucketTracker {
    current: AttentionBucket,
    pending: Option<(AttentionBucket, u8)>,
}

/// Maintains attention-bucket hysteresis and hover-freeze row stability across ticks.
#[derive(Debug, Clone, Default)]
pub struct WorkloadStabilizer {
    trackers: HashMap<String, BucketTracker>,
    frozen_order: Vec<String>,
    hover_frozen: bool,
}

impl WorkloadStabilizer {
    const HYSTERESIS_TICKS: u8 = 2;

    /// Creates a fresh stabilizer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Toggles hover/cursor row-order freeze so rows never jump under selection.
    pub fn set_hover_frozen(&mut self, frozen: bool) {
        self.hover_frozen = frozen;
    }

    /// Whether row ordering is currently locked.
    #[must_use]
    pub const fn is_hover_frozen(&self) -> bool {
        self.hover_frozen
    }

    /// Updates attention classifications and returns stabilized, ordered workloads.
    pub fn update(
        &mut self,
        groups: Vec<WorkloadGroup>,
        snapshot_pressured: bool,
    ) -> Vec<StabilizedWorkload> {
        let mut live_ids = HashSet::with_capacity(groups.len());
        let mut out = Vec::with_capacity(groups.len());

        for group in groups {
            let _ = live_ids.insert(group.id.clone());
            let target = classify_raw(&group, snapshot_pressured);
            let bucket = self.step_tracker(&group.id, target);
            out.push(StabilizedWorkload { group, bucket });
        }

        self.trackers.retain(|id, _| live_ids.contains(id));

        if self.hover_frozen && !self.frozen_order.is_empty() {
            let order_index: HashMap<&str, usize> = self
                .frozen_order
                .iter()
                .enumerate()
                .map(|(i, id)| (id.as_str(), i))
                .collect();
            out.sort_by(|a, b| {
                let ia = order_index
                    .get(a.group.id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                let ib = order_index
                    .get(b.group.id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                ia.cmp(&ib).then_with(|| a.group.id.cmp(&b.group.id))
            });
        } else {
            out.sort_by(|a, b| {
                a.bucket
                    .cmp(&b.bucket)
                    .then_with(|| {
                        b.group
                            .cpu_pct
                            .partial_cmp(&a.group.cpu_pct)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| b.group.rss.cmp(&a.group.rss))
                    .then_with(|| a.group.id.cmp(&b.group.id))
            });
            self.frozen_order = out.iter().map(|w| w.group.id.clone()).collect();
        }

        out
    }

    fn step_tracker(&mut self, id: &str, target: AttentionBucket) -> AttentionBucket {
        if let Some(tracker) = self.trackers.get_mut(id) {
            if tracker.current == target {
                tracker.pending = None;
                return tracker.current;
            }
            match tracker.pending {
                Some((pending_bucket, count)) if pending_bucket == target => {
                    let next_count = count.saturating_add(1);
                    if next_count >= Self::HYSTERESIS_TICKS {
                        tracker.current = target;
                        tracker.pending = None;
                    } else {
                        tracker.pending = Some((target, next_count));
                    }
                }
                _ => {
                    tracker.pending = Some((target, 1));
                }
            }
            tracker.current
        } else {
            self.trackers.insert(
                id.to_string(),
                BucketTracker {
                    current: target,
                    pending: None,
                },
            );
            target
        }
    }
}

fn classify_raw(group: &WorkloadGroup, snapshot_pressured: bool) -> AttentionBucket {
    let high_pressure_actor = group.cpu_pct >= 120.0
        || group.io_bytes_per_sec >= 50 * 1024 * 1024
        || (group.vram.as_u64() >= 1024 * 1024 * 1024 && group.cpu_pct >= 50.0);

    if snapshot_pressured && high_pressure_actor {
        AttentionBucket::Pressured
    } else if group.cpu_pct >= 5.0 || group.io_bytes_per_sec >= 1_048_576 || group.vram.as_u64() > 0
    {
        AttentionBucket::Active
    } else {
        AttentionBucket::Idle
    }
}

/// Groups raw OS processes into logical workloads by Rex block, root process tree, or directory.
#[must_use]
pub fn group_workloads(processes: &[ProcessSample]) -> Vec<WorkloadGroup> {
    let by_pid: HashMap<u32, usize> = processes
        .iter()
        .enumerate()
        .map(|(idx, proc_sample)| (proc_sample.pid.get(), idx))
        .collect();

    let mut groups: HashMap<String, WorkloadGroup> = HashMap::new();

    for proc_sample in processes {
        let (key, label, directory, rex_block) =
            resolve_group_identity(proc_sample, &by_pid, processes);
        let safe_cpu = if proc_sample.cpu_pct.is_finite() {
            proc_sample.cpu_pct.max(0.0)
        } else {
            0.0
        };

        let entry = groups.entry(key.clone()).or_insert_with(|| WorkloadGroup {
            id: key,
            label,
            directory,
            rex_block,
            proc_count: 0,
            cpu_pct: 0.0,
            rss: Bytes(0),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            members: Vec::new(),
        });

        entry.proc_count = entry.proc_count.saturating_add(1);
        entry.cpu_pct += safe_cpu;
        entry.rss = Bytes(entry.rss.as_u64().saturating_add(proc_sample.rss.as_u64()));
        entry.vram = Bytes(
            entry
                .vram
                .as_u64()
                .saturating_add(proc_sample.vram.as_u64()),
        );
        entry.io_bytes_per_sec = entry
            .io_bytes_per_sec
            .saturating_add(proc_sample.io_bytes_per_sec);

        if entry.directory.is_empty()
            && let Some(cwd) = proc_sample.cwd.as_deref()
            && !cwd.is_empty()
        {
            entry.directory = cwd.to_string();
        }

        entry.members.push(ProcessEntry {
            pid: proc_sample.pid,
            name: proc_sample.name.clone(),
            cmdline: proc_sample.cmdline.clone(),
            cpu_pct: safe_cpu,
            rss: proc_sample.rss,
        });
    }

    let mut result: Vec<WorkloadGroup> = groups.into_values().collect();
    for group in &mut result {
        if group.directory.is_empty() {
            group.directory = String::from("-");
        }
        group.members.sort_by(|a, b| {
            b.cpu_pct
                .partial_cmp(&a.cpu_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.rss.cmp(&a.rss))
                .then_with(|| a.pid.cmp(&b.pid))
        });
    }
    result.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.rss.cmp(&a.rss))
            .then_with(|| a.id.cmp(&b.id))
    });
    result
}

fn resolve_group_identity(
    sample: &ProcessSample,
    by_pid: &HashMap<u32, usize>,
    processes: &[ProcessSample],
) -> (String, String, String, Option<String>) {
    let mut visited = HashSet::new();
    let mut current = sample;
    let mut rex_found = sample.rex_block.clone();
    let _ = visited.insert(sample.pid.get());

    while current.ppid > 1 {
        if !visited.insert(current.ppid) {
            break;
        }
        let Some(&parent_idx) = by_pid.get(&current.ppid) else {
            break;
        };
        let parent = &processes[parent_idx];
        if rex_found.is_none() && parent.rex_block.is_some() {
            rex_found.clone_from(&parent.rex_block);
        }
        if is_session_boundary(&parent.name) {
            break;
        }
        current = parent;
    }

    if let Some(block) = rex_found {
        let dir = current
            .cwd
            .as_deref()
            .or(sample.cwd.as_deref())
            .unwrap_or("")
            .to_string();
        return (
            format!("rex:{block}"),
            current.name.clone(),
            dir,
            Some(block),
        );
    }

    let dir = current
        .cwd
        .as_deref()
        .or(sample.cwd.as_deref())
        .unwrap_or("")
        .to_string();
    let key = format!("tree:{}:{}", current.pid.get(), current.name);
    (key, current.name.clone(), dir, None)
}

fn is_session_boundary(name: &str) -> bool {
    matches!(
        name,
        "systemd" | "init" | "launchd" | "sshd" | "tmux: server" | "rex-server"
    )
}
