use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::profiles::{Grouping, SortBy};
use crate::types::{AttentionBucket, Bytes, NonNegF32, Pid, ProcessSample};

/// Primary subsystem causing pressure, used to attribute the right workloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PressureDomain {
    #[default]
    None,
    Cpu,
    Memory,
    Gpu,
    Io,
}

/// System-wide pressure context passed to workload classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PressureContext {
    pub domain: PressureDomain,
    pub total_ram: Bytes,
}

/// Individual process entry displayed inside a [`WorkloadGroup`] inspector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: Pid,
    pub name: Arc<str>,
    pub cmdline: Arc<str>,
    pub cwd: Option<Arc<str>>,
    pub cpu_pct: NonNegF32,
    pub rss: Bytes,
}

/// Collapsed workload tree grouping related processes by session tag or process tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadGroup {
    pub id: String,
    pub label: String,
    pub directory: String,
    pub session_tag: Option<String>,
    pub proc_count: usize,
    pub cpu_pct: NonNegF32,
    pub rss: Bytes,
    pub vram: Bytes,
    pub io_bytes_per_sec: u64,
    pub members: Vec<ProcessEntry>,
}

impl WorkloadGroup {
    #[must_use]
    pub fn application_name(&self) -> &str {
        let label = self.label.as_str();
        let executable = label
            .get(..label.len().saturating_sub(4))
            .filter(|_| {
                label
                    .get(label.len().saturating_sub(4)..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".exe"))
            })
            .unwrap_or(label);
        [
            ("codex", "Codex"),
            ("claude", "Claude Code"),
            ("claude-code", "Claude Code"),
            ("antigravity", "Antigravity"),
            ("rex", "Rex"),
            ("rex-server", "Rex"),
            ("ssh", "SSH"),
        ]
        .into_iter()
        .find(|(raw, _)| executable.eq_ignore_ascii_case(raw))
        .map_or_else(
            || {
                if executable.starts_with("qemu-system-") {
                    "QEMU"
                } else {
                    label
                }
            },
            |(_, display)| display,
        )
    }

    #[must_use]
    pub fn project_name(&self) -> Option<String> {
        // Only explicitly supplied human-readable tags are project labels. Other
        // session tags are opaque navigation identifiers and may be reused by terminals.
        if let Some(explicit) = self
            .session_tag
            .as_deref()
            .and_then(|tag| tag.strip_prefix("baro:"))
            .map(str::trim)
            .filter(|label| !label.is_empty())
        {
            return Some(visible_identity(explicit));
        }
        let project = project_directory(&self.directory)?;
        let mut chars = project.chars();
        let first = chars.next()?;
        Some(visible_identity(&format!(
            "{}{}",
            first.to_uppercase(),
            chars.as_str()
        )))
    }

    #[must_use]
    pub fn display_name(&self) -> String {
        let application = visible_identity(self.application_name());
        match self.project_name() {
            Some(project) => format!("{application} · {project}"),
            None => application,
        }
    }

    #[must_use]
    pub fn matches_query(&self, query: &str) -> bool {
        let needle = query.trim().to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&needle);
        needle.is_empty()
            || matches(&self.label)
            || matches(&self.display_name())
            || matches(&self.directory)
            || self.session_tag.as_deref().is_some_and(matches)
            || self.members.iter().any(|member| matches(&member.name))
    }
}

fn visible_identity(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn project_directory(directory: &str) -> Option<&str> {
    // Remote paths use the host's syntax, which can differ from the client.
    let windows = directory.as_bytes().get(1) == Some(&b':');
    let path = if windows {
        let path = directory.get(2..)?;
        if !path.starts_with(['/', '\\']) {
            return None;
        }
        path
    } else {
        directory
            .strip_prefix("~/")
            .or_else(|| directory.strip_prefix('/'))?
    };
    let mut parts = path
        .split(|c| c == '/' || (windows && c == '\\'))
        .filter(|part| !part.is_empty());
    if parts.clone().any(|part| matches!(part, "." | "..")) {
        return None;
    }
    let mut root = parts.next()?;
    if matches!(root, "home" | "Users") {
        parts.next()?;
        root = parts.next()?;
    }
    matches!(root, "repos" | "projects" | "work" | "code")
        .then(|| parts.next())
        .flatten()
}

/// Workload paired with its stabilized attention bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StabilizedWorkload {
    pub group: WorkloadGroup,
    pub bucket: AttentionBucket,
}

#[derive(Debug, Clone, Copy)]
struct RowTracker {
    rank: Option<LiveRank>,
    position: Option<(usize, AttentionBucket)>,
    current: AttentionBucket,
    pending: Option<AttentionBucket>,
}

#[derive(Debug, Clone, Copy)]
struct LiveRank {
    sort: SortBy,
    value: u64,
    pending: Option<std::cmp::Ordering>,
}

impl LiveRank {
    fn update(&mut self, sort: SortBy, value: u64) {
        // Near ties and isolated spikes shouldn't trade places on each refresh.
        // Allow a full CPU point of noise even for nearly idle processes.
        let tolerance = (self.value / 10).max(if sort == SortBy::Cpu { 100 } else { 0 });
        let direction = value.cmp(&self.value);
        if self.sort == sort && self.value.abs_diff(value) <= tolerance {
            self.pending = None;
        } else if self.sort != sort || self.pending == Some(direction) {
            self.value = value;
            self.sort = sort;
            self.pending = None;
        } else {
            self.pending = Some(direction);
        }
    }
}

fn rank_value(group: &WorkloadGroup, sort: SortBy) -> u64 {
    match sort {
        SortBy::Cpu => (group.cpu_pct.value() * 100.0).round() as u64,
        SortBy::Memory => group.rss.as_u64(),
        SortBy::Io => group.io_bytes_per_sec,
        SortBy::Vram => group.vram.as_u64(),
        SortBy::Name => 0,
    }
}

/// Maintains attention-bucket hysteresis and hover-freeze row/bucket stability across live ticks.
#[derive(Debug, Clone, Default)]
pub struct WorkloadStabilizer {
    trackers: HashMap<String, RowTracker>,
    last_context: PressureContext,
    hover_frozen: bool,
}

impl WorkloadStabilizer {
    /// Creates a fresh stabilizer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Toggles hover/cursor row-order and bucket freeze so rows never jump under selection.
    pub fn set_hover_frozen(&mut self, frozen: bool) {
        self.hover_frozen = frozen;
    }

    /// Whether row ordering and buckets are currently locked.
    #[must_use]
    pub const fn is_hover_frozen(&self) -> bool {
        self.hover_frozen
    }

    /// Updates attention classifications and returns stabilized workloads in canonical display order.
    pub fn update(
        &mut self,
        groups: Vec<WorkloadGroup>,
        ctx: PressureContext,
    ) -> Vec<StabilizedWorkload> {
        self.update_sorted(groups, ctx, SortBy::Cpu)
    }

    /// Advances bucket hysteresis once per new live sample.
    pub fn update_sorted(
        &mut self,
        groups: Vec<WorkloadGroup>,
        ctx: PressureContext,
        sort: SortBy,
    ) -> Vec<StabilizedWorkload> {
        self.last_context = ctx;
        let mut previous = std::mem::take(&mut self.trackers);
        let frozen = self.hover_frozen && !previous.is_empty();
        let tail = previous
            .values()
            .filter_map(|t| t.position)
            .max()
            .map(|(_, bucket)| bucket);
        self.trackers.reserve(groups.len());
        let mut out = Vec::with_capacity(groups.len());
        for group in groups {
            let target = classify_raw(&group, ctx);
            let (id, mut tracker) = previous
                .remove_entry(&group.id)
                .unwrap_or_else(|| (group.id.clone(), RowTracker::new(target)));
            tracker.observe(target, &group, sort);
            let bucket = if frozen {
                // Append arrivals without splitting an existing bucket in two.
                tracker.position.map_or_else(
                    || tail.map_or(tracker.current, |last| last.max(tracker.current)),
                    |(_, bucket)| bucket,
                )
            } else {
                tracker.current
            };
            self.trackers.insert(id, tracker);
            out.push(StabilizedWorkload { group, bucket });
        }
        if !frozen && sort == SortBy::Name {
            sort_workloads(&mut out, sort);
        } else {
            out.sort_by_cached_key(|row| {
                let tracker = self.trackers.get(&row.group.id);
                let position = tracker
                    .and_then(|t| t.position)
                    .map_or(usize::MAX, |(i, _)| i);
                let rank = tracker.and_then(|t| t.rank).map_or(0, |r| r.value);
                (
                    row.bucket,
                    if frozen { position } else { 0 },
                    std::cmp::Reverse(rank),
                    position,
                )
            });
        }
        self.remember_positions(&out);
        out
    }

    fn remember_positions(&mut self, rows: &[StabilizedWorkload]) {
        for (i, row) in rows.iter().enumerate() {
            if let Some(tracker) = self.trackers.get_mut(&row.group.id) {
                tracker.position = Some((i, row.bucket));
            }
        }
    }

    /// Reapply view options without counting the current frame twice for hysteresis.
    pub fn reproject(
        &mut self,
        groups: Vec<WorkloadGroup>,
        ctx: PressureContext,
        sort: SortBy,
    ) -> Vec<StabilizedWorkload> {
        // Changing warning rules can immediately change which workloads caused pressure.
        if self.last_context != ctx {
            self.trackers.clear();
            self.last_context = ctx;
        }
        for tracker in self.trackers.values_mut() {
            tracker.rank = None;
        }
        let mut out: Vec<_> = groups
            .into_iter()
            .map(|group| {
                let bucket = self
                    .trackers
                    .entry(group.id.clone())
                    .or_insert_with(|| RowTracker::new(classify_raw(&group, ctx)))
                    .current;
                StabilizedWorkload { group, bucket }
            })
            .collect();
        sort_workloads(&mut out, sort);
        self.remember_positions(&out);
        out
    }
}

impl RowTracker {
    fn new(current: AttentionBucket) -> Self {
        Self {
            rank: None,
            position: None,
            current,
            pending: None,
        }
    }

    fn observe(&mut self, target: AttentionBucket, group: &WorkloadGroup, sort: SortBy) {
        let value = rank_value(group, sort);
        let rank = self.rank.get_or_insert(LiveRank {
            sort,
            value,
            pending: None,
        });
        rank.update(sort, value);
        if self.current == target {
            self.pending = None;
        } else if self.pending == Some(target) {
            self.current = target;
            self.pending = None;
        } else {
            self.pending = Some(target);
        }
    }
}

/// Stateless classification for scrubbed historical frames so scrubbing never mutates live hysteresis.
#[must_use]
pub fn classify_historical(
    groups: Vec<WorkloadGroup>,
    ctx: PressureContext,
) -> Vec<StabilizedWorkload> {
    classify_historical_sorted(groups, ctx, SortBy::Cpu)
}

#[must_use]
pub fn classify_historical_sorted(
    groups: Vec<WorkloadGroup>,
    ctx: PressureContext,
    sort: SortBy,
) -> Vec<StabilizedWorkload> {
    let mut out: Vec<StabilizedWorkload> = groups
        .into_iter()
        .map(|group| {
            let bucket = classify_raw(&group, ctx);
            StabilizedWorkload { group, bucket }
        })
        .collect();
    sort_workloads(&mut out, sort);
    out
}

fn sort_workloads(rows: &mut [StabilizedWorkload], sort: SortBy) {
    rows.sort_by(|a, b| compare(a, b, sort));
}

fn compare(a: &StabilizedWorkload, b: &StabilizedWorkload, sort: SortBy) -> std::cmp::Ordering {
    a.bucket
        .cmp(&b.bucket)
        .then_with(|| match sort {
            SortBy::Cpu => std::cmp::Ordering::Equal,
            SortBy::Memory => b.group.rss.cmp(&a.group.rss),
            SortBy::Io => b.group.io_bytes_per_sec.cmp(&a.group.io_bytes_per_sec),
            SortBy::Vram => b.group.vram.cmp(&a.group.vram),
            SortBy::Name => a
                .group
                .label
                .cmp(&b.group.label)
                .then_with(|| a.group.id.cmp(&b.group.id)),
        })
        .then_with(|| b.group.cpu_pct.cmp(&a.group.cpu_pct))
        .then_with(|| b.group.rss.cmp(&a.group.rss))
        .then_with(|| a.group.id.cmp(&b.group.id))
}

fn classify_raw(group: &WorkloadGroup, ctx: PressureContext) -> AttentionBucket {
    let is_actor = match ctx.domain {
        PressureDomain::None => false,
        PressureDomain::Cpu => group.cpu_pct.value() >= 95.0,
        PressureDomain::Memory => {
            let ram = ctx.total_ram.as_u64();
            if ram > 0 {
                u128::from(group.rss.as_u64()) * 100 >= u128::from(ram) * 15
            } else {
                group.rss.as_u64() >= 4 * 1024 * 1024 * 1024
            }
        }
        PressureDomain::Gpu => group.vram.as_u64() >= 1_073_741_824,
        PressureDomain::Io => {
            group.io_bytes_per_sec >= 10 * 1024 * 1024 || group.cpu_pct.value() >= 120.0
        }
    };

    if is_actor {
        AttentionBucket::Pressured
    } else if group.cpu_pct.value() >= 5.0
        || group.io_bytes_per_sec >= 1_048_576
        || group.vram.as_u64() > 0
    {
        AttentionBucket::Active
    } else {
        AttentionBucket::Idle
    }
}

/// Groups raw OS processes into logical workloads by session tag or process tree.
#[must_use]
pub fn group_workloads(processes: &[ProcessSample]) -> Vec<WorkloadGroup> {
    group_by(processes, Grouping::Workload)
}

/// Returns whether `id` exists under any unfiltered workload or process grouping for `processes`.
#[must_use]
pub fn contains_workload_id(processes: &[ProcessSample], id: &str) -> bool {
    group_by(processes, Grouping::Workload)
        .iter()
        .any(|g| g.id == id)
        || group_by(processes, Grouping::Process)
            .iter()
            .any(|g| g.id == id)
}

pub(crate) fn group_by(processes: &[ProcessSample], grouping: Grouping) -> Vec<WorkloadGroup> {
    let by_pid: HashMap<u32, usize> = processes
        .iter()
        .enumerate()
        .map(|(idx, proc_sample)| (proc_sample.pid.get(), idx))
        .collect();

    let mut groups: HashMap<String, WorkloadGroup> = HashMap::new();

    for proc_sample in processes {
        let (key, fallback_label, session_tag) = match grouping {
            Grouping::Workload => resolve_group_identity(proc_sample, &by_pid, processes),
            Grouping::Process => (
                format!("pid:{}:{}", proc_sample.pid.get(), proc_sample.name),
                proc_sample.name.to_string(),
                proc_sample.session_tag.as_deref().map(str::to_owned),
            ),
        };

        let entry = groups.entry(key.clone()).or_insert_with(|| WorkloadGroup {
            id: key,
            label: fallback_label,
            directory: String::new(),
            session_tag,
            proc_count: 0,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes(0),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            members: Vec::new(),
        });

        entry.proc_count = entry.proc_count.saturating_add(1);
        entry.cpu_pct = entry.cpu_pct.saturating_add(proc_sample.cpu_pct);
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

        entry.members.push(ProcessEntry {
            pid: proc_sample.pid,
            name: Arc::clone(&proc_sample.name),
            cmdline: Arc::clone(&proc_sample.cmdline),
            cwd: proc_sample.cwd.clone(),
            cpu_pct: proc_sample.cpu_pct,
            rss: proc_sample.rss,
        });
    }

    let mut result: Vec<WorkloadGroup> = groups.into_values().collect();
    for group in &mut result {
        group.members.sort_by(|a, b| {
            b.cpu_pct
                .cmp(&a.cpu_pct)
                .then_with(|| b.rss.cmp(&a.rss))
                .then_with(|| a.pid.cmp(&b.pid))
        });

        let member_pids: HashSet<u32> = group.members.iter().map(|m| m.pid.get()).collect();
        // Pick label & directory from the shallowest non-shell member so CPU bursts in children never flicker names.
        let primary = group
            .members
            .iter()
            .filter(|m| !is_shell(&m.name))
            .min_by_key(|m| {
                (
                    member_depth(m.pid.get(), &member_pids, &by_pid, processes),
                    m.pid.get(),
                )
            })
            .or_else(|| {
                group.members.iter().min_by_key(|m| {
                    (
                        member_depth(m.pid.get(), &member_pids, &by_pid, processes),
                        m.pid.get(),
                    )
                })
            });

        if let Some(m) = primary {
            group.label = m.name.as_ref().to_string();
            if let Some(cwd) = &m.cwd
                && !cwd.is_empty()
            {
                group.directory = cwd.as_ref().to_string();
            }
        }
        if group.directory.is_empty() {
            group.directory = group
                .members
                .iter()
                .filter_map(|m| Some((m.pid, m.cwd.as_deref().filter(|c| !c.is_empty())?)))
                .min_by_key(|(pid, _)| pid.get())
                .map_or("-", |(_, cwd)| cwd)
                .to_string();
        }
    }

    result.sort_by(|a, b| {
        b.cpu_pct
            .cmp(&a.cpu_pct)
            .then_with(|| b.rss.cmp(&a.rss))
            .then_with(|| a.id.cmp(&b.id))
    });
    result
}

fn member_depth(
    pid: u32,
    member_pids: &HashSet<u32>,
    by_pid: &HashMap<u32, usize>,
    processes: &[ProcessSample],
) -> usize {
    let mut depth = 0_usize;
    let mut cur_pid = pid;
    let mut visited = HashSet::new();
    let _ = visited.insert(cur_pid);
    while let Some(&idx) = by_pid.get(&cur_pid)
        && let Some(proc_item) = processes.get(idx)
        && proc_item.ppid > 1
        && member_pids.contains(&proc_item.ppid)
        && visited.insert(proc_item.ppid)
    {
        depth = depth.saturating_add(1);
        cur_pid = proc_item.ppid;
    }
    depth
}

fn resolve_group_identity(
    sample: &ProcessSample,
    by_pid: &HashMap<u32, usize>,
    processes: &[ProcessSample],
) -> (String, String, Option<String>) {
    if let Some(tag) = &sample.session_tag {
        let tag_str = tag.as_ref().to_string();
        return (
            format!("session:{tag_str}"),
            sample.name.as_ref().to_string(),
            Some(tag_str),
        );
    }

    let mut visited = HashSet::new();
    let mut current = sample;
    let _ = visited.insert(sample.pid.get());

    while current.ppid > 1 {
        if !visited.insert(current.ppid) {
            break;
        }
        let Some(&parent_idx) = by_pid.get(&current.ppid) else {
            break;
        };
        let Some(parent) = processes.get(parent_idx) else {
            break;
        };
        if is_session_boundary(&parent.name) {
            break;
        }
        // Children whose `environ` failed with EACCES/env-i inherit their pre-boundary ancestor tag.
        if let Some(tag) = &parent.session_tag {
            let tag_str = tag.as_ref().to_string();
            return (
                format!("session:{tag_str}"),
                parent.name.as_ref().to_string(),
                Some(tag_str),
            );
        }
        current = parent;
    }

    let key = format!("tree:{}:{}", current.pid.get(), current.name);
    (key, current.name.as_ref().to_string(), None)
}

fn is_session_boundary(name: &str) -> bool {
    matches!(
        name,
        "systemd"
            | "init"
            | "launchd"
            | "sshd"
            | "tmux"
            | "tmux: server"
            | "zellij"
            | "screen"
            | "rex"
            | "rex-server"
            | "ghostty"
            | "alacritty"
            | "kitty"
            | "wezterm"
            | "wezterm-gui"
            | "wezterm-mux-server"
            | "Hyprland"
            | "hyprland"
            | "gnome-shell"
            | "kwin_wayland"
            | "sway"
    )
}

pub(crate) fn is_shell(name: &str) -> bool {
    matches!(name, "bash" | "zsh" | "sh" | "dash" | "fish" | "nu")
}
