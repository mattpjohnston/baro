use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::Arc;

use crate::lens::evaluate_subsystems;
use crate::types::{HealthState, SystemSnapshot};

/// Number of newest frames kept with full uncompacted process lists for fine-grained scrubbing.
pub const AGED_FULL_RECENT_FRAMES: usize = 30;
/// Target maximum number of processes retained per aged historical frame (plus ancestor PIDs).
pub const AGED_COMPACT_MAX_PROCESSES: usize = 32;

const INITIAL_RING_RESERVE: usize = 64;
const TWO_GIB_BYTES: u64 = 2 * 1_073_741_824;
const FOUR_GIB_BYTES: u64 = 4 * 1_073_741_824;

/// Fixed-capacity ring buffer storing recent [`SystemSnapshot`] history for time-travel scrubbing.
#[derive(Debug, Clone)]
pub struct HistoryStore {
    frames: VecDeque<Arc<SystemSnapshot>>,
    capacity: NonZeroUsize,
    compacted_through_ts: Option<u64>,
    deferred_pinned_ts: Option<u64>,
    last_evicted_ts: Option<u64>,
}

impl HistoryStore {
    /// Creates an empty ring buffer with a non-zero frame capacity, growing lazily up to `capacity`.
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            frames: VecDeque::with_capacity(capacity.get().min(INITIAL_RING_RESERVE)),
            capacity,
            compacted_through_ts: None,
            deferred_pinned_ts: None,
            last_evicted_ts: None,
        }
    }

    /// Creates a zero-allocation ring buffer (used for inactive peer slots until frames arrive).
    #[must_use]
    pub const fn new_empty_lazy(capacity: NonZeroUsize) -> Self {
        Self {
            frames: VecDeque::new(),
            capacity,
            compacted_through_ts: None,
            deferred_pinned_ts: None,
            last_evicted_ts: None,
        }
    }

    /// Wraps an already-chronological list of shared snapshots without deep-cloning frames.
    ///
    /// Used by daemon query handlers to snapshot immutable `Arc<SystemSnapshot>` handles under
    /// the collector mutex and run read-only analysis (`peak_pair`, summary scans) lock-free.
    #[must_use]
    pub fn from_shared_frames(frames: Vec<Arc<SystemSnapshot>>, capacity: NonZeroUsize) -> Self {
        let effective_capacity =
            NonZeroUsize::new(frames.len()).map_or(capacity, |n| n.max(capacity));
        Self {
            frames: VecDeque::from(frames),
            capacity: effective_capacity,
            compacted_through_ts: None,
            deferred_pinned_ts: None,
            last_evicted_ts: None,
        }
    }

    /// Creates a ring buffer sized for 5 minutes at 1 Hz (300 frames).
    #[must_use]
    pub fn default_five_minutes() -> Self {
        let cap = NonZeroUsize::MIN.saturating_add(299);
        Self::new(cap)
    }

    /// Creates a ring buffer sized for 15 minutes at 1 Hz (900 frames).
    #[must_use]
    pub fn default_fifteen_minutes() -> Self {
        let cap = NonZeroUsize::MIN.saturating_add(899);
        Self::new(cap)
    }

    /// Returns chronological snapshots strictly newer than `since_ts_ms`, or all retained samples for `None`.
    #[must_use]
    pub fn backfill_since(&self, since_ts_ms: Option<u64>) -> Vec<Arc<SystemSnapshot>> {
        let start = since_ts_ms.map_or(0, |ts| {
            self.frames
                .partition_point(|frame| frame.timestamp_ms <= ts)
        });
        self.frames.range(start..).cloned().collect()
    }

    /// Returns chronological snapshots inside the inclusive `[from_ms, to_ms]` window.
    #[must_use]
    pub fn backfill_window(
        &self,
        from_ms: Option<u64>,
        to_ms: Option<u64>,
    ) -> Vec<Arc<SystemSnapshot>> {
        let (start, end) = self.window_bounds(from_ms, to_ms);
        self.frames.range(start..end).cloned().collect()
    }

    /// Iterates chronological snapshots inside the inclusive `[from_ms, to_ms]` window without cloning.
    pub fn iter_window(
        &self,
        from_ms: Option<u64>,
        to_ms: Option<u64>,
    ) -> impl Iterator<Item = &SystemSnapshot> {
        let (start, end) = self.window_bounds(from_ms, to_ms);
        self.frames.range(start..end).map(Arc::as_ref)
    }

    fn window_bounds(&self, from_ms: Option<u64>, to_ms: Option<u64>) -> (usize, usize) {
        if let (Some(from), Some(to)) = (from_ms, to_ms)
            && from > to
        {
            return (0, 0);
        }
        let start = from_ms.map_or(0, |from| {
            self.frames
                .partition_point(|frame| frame.timestamp_ms < from)
        });
        let end = to_ms.map_or(self.frames.len(), |to| {
            self.frames
                .partition_point(|frame| frame.timestamp_ms <= to)
        });
        if start >= end { (0, 0) } else { (start, end) }
    }

    /// Pushes a snapshot, enforcing monotonic timestamps and bounded ring capacity.
    pub fn push(&mut self, mut snapshot: SystemSnapshot) {
        if let Some(prev) = self.frames.back_mut()
            && snapshot.timestamp_ms <= prev.timestamp_ms
            && prev.timestamp_ms == u64::MAX
        {
            snapshot.timestamp_ms = u64::MAX;
            *prev = Arc::new(snapshot);
            if self.compacted_through_ts == Some(u64::MAX) {
                self.compacted_through_ts = self
                    .frames
                    .len()
                    .checked_sub(2)
                    .and_then(|idx| self.frames.get(idx))
                    .map(|f| f.timestamp_ms);
            }
            if self.deferred_pinned_ts == Some(u64::MAX) {
                self.deferred_pinned_ts = None;
            }
        } else {
            if let Some(prev) = self.frames.back().map(Arc::as_ref)
                && snapshot.timestamp_ms <= prev.timestamp_ms
            {
                snapshot.timestamp_ms = prev.timestamp_ms.saturating_add(1);
            }
            if self.frames.len() == self.capacity.get()
                && let Some(evicted) = self.frames.pop_front()
            {
                self.last_evicted_ts = Some(evicted.timestamp_ms);
            }
            self.frames.push_back(Arc::new(snapshot));
        }

        debug_assert!(self.frames.len() <= self.capacity.get());
        debug_assert!(
            self.frames
                .iter()
                .zip(self.frames.iter().skip(1))
                .all(|(a, b)| a.timestamp_ms < b.timestamp_ms)
        );
    }

    /// Compacts aged frames older than the newest `keep_full_recent` snapshots so long-lived
    /// client ring buffers keep bounded process-list memory while preserving recent scrub detail.
    ///
    /// A currently paused/scrubbed frame matching `pinned_ts` is left intact until unpinned.
    pub fn compact_aged_processes(
        &mut self,
        keep_full_recent: usize,
        max_aged_procs: usize,
        pinned_ts: Option<u64>,
    ) {
        let cutoff = self.frames.len().saturating_sub(keep_full_recent);
        if cutoff == 0 {
            return;
        }
        if let Some(prev_deferred) = self.deferred_pinned_ts
            && Some(prev_deferred) != pinned_ts
        {
            let pos = self
                .frames
                .partition_point(|frame| frame.timestamp_ms < prev_deferred);
            if pos < cutoff
                && let Some(frame) = self.frames.get_mut(pos)
                && frame.timestamp_ms == prev_deferred
            {
                compact_snapshot_processes(Arc::make_mut(frame), max_aged_procs);
            }
            self.deferred_pinned_ts = None;
        }
        let start = self.compacted_through_ts.map_or(0, |ts| {
            self.frames
                .partition_point(|frame| frame.timestamp_ms <= ts)
        });
        for idx in start..cutoff {
            if let Some(frame) = self.frames.get_mut(idx) {
                if Some(frame.timestamp_ms) == pinned_ts {
                    self.deferred_pinned_ts = pinned_ts;
                } else {
                    compact_snapshot_processes(Arc::make_mut(frame), max_aged_procs);
                }
            }
        }
        if let Some(last_compacted) = self.frames.get(cutoff.saturating_sub(1)) {
            self.compacted_through_ts = Some(last_compacted.timestamp_ms);
        }
    }

    /// Oldest retained snapshot.
    #[must_use]
    pub fn oldest(&self) -> Option<&SystemSnapshot> {
        self.frames.front().map(Arc::as_ref)
    }

    /// Timestamp of the most recently evicted frame when the ring reached capacity, if any.
    #[must_use]
    pub const fn last_evicted_ts(&self) -> Option<u64> {
        self.last_evicted_ts
    }

    /// Most recent snapshot.
    #[must_use]
    pub fn latest(&self) -> Option<&SystemSnapshot> {
        self.frames.back().map(Arc::as_ref)
    }

    /// Snapshot at index `0..len()`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&SystemSnapshot> {
        self.frames.get(index).map(Arc::as_ref)
    }

    /// Finds the first frame at or after the timestamp, clamped to the retained range.
    #[must_use]
    pub fn index_by_timestamp(&self, timestamp_ms: u64) -> Option<usize> {
        if self.frames.is_empty() {
            return None;
        }
        let pos = self
            .frames
            .partition_point(|frame| frame.timestamp_ms < timestamp_ms);
        Some(pos.min(self.frames.len().saturating_sub(1)))
    }

    /// Pins and comparisons must never substitute a neighbour for a missing reading.
    #[must_use]
    pub fn exact_index(&self, timestamp_ms: u64) -> Option<usize> {
        let idx = self.index_by_timestamp(timestamp_ms)?;
        (self.get(idx)?.timestamp_ms == timestamp_ms).then_some(idx)
    }

    /// Number of stored frames.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether no frames are stored yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Maximum retained frames.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity.get()
    }

    /// Iterates stored frames from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &SystemSnapshot> {
        self.frames.iter().map(Arc::as_ref)
    }

    /// Whole seconds separating frame `index` from the latest frame.
    #[must_use]
    pub fn offset_secs(&self, index: usize) -> Option<u64> {
        let newest = self.frames.back()?;
        let target = self.frames.get(index)?;
        Some(newest.timestamp_ms.saturating_sub(target.timestamp_ms) / 1_000)
    }

    /// Index of the highest-pressure snapshot in the ring buffer (for quick spike inspection).
    #[must_use]
    pub fn find_peak_pressure_index(&self) -> Option<usize> {
        self.frames
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                snapshot_pressure_score(a).total_cmp(&snapshot_pressure_score(b))
            })
            .map(|(idx, _)| idx)
    }

    /// Selects the most severe retained observation, favoring real constraints over notices.
    #[must_use]
    pub fn find_peak_spike_index(&self) -> Option<usize> {
        self.find_peak_spike_index_by(|frame| evaluate_subsystems(frame).worst())
    }

    /// Resolves the active frame index for an optional scrubbed timestamp (`None` = latest live frame).
    #[must_use]
    pub fn active_index_for(&self, pinned_timestamp_ms: Option<u64>) -> Option<usize> {
        if self.is_empty() {
            return None;
        }
        match pinned_timestamp_ms {
            None => Some(self.len().saturating_sub(1)),
            Some(timestamp_ms) => self.exact_index(timestamp_ms),
        }
    }

    /// Uses the supplied lens's warning rules to rank the retained samples.
    #[must_use]
    pub fn find_peak_spike_index_by(
        &self,
        health: impl Fn(&SystemSnapshot) -> HealthState,
    ) -> Option<usize> {
        self.frames
            .iter()
            .enumerate()
            .filter_map(|(idx, frame)| {
                let severity = health(frame);
                (severity != HealthState::Healthy).then(|| {
                    let score = if severity == HealthState::Notice {
                        frame.network.peak_counter_rate() as f32
                    } else {
                        snapshot_pressure_score(frame)
                    };
                    (idx, severity, score)
                })
            })
            .max_by(|(_, a, a_score), (_, b, b_score)| {
                a.cmp(b).then_with(|| a_score.total_cmp(b_score))
            })
            .map(|(idx, _, _)| idx)
    }
}

/// Compacts `snapshot.processes` to at most `max_procs` multi-domain pressure culprits
/// (reserving top RSS, I/O, VRAM, and CPU slots) plus lens-critical representatives and
/// parent-PID ancestor chains, shrinking excess capacity and recording omitted count.
pub fn compact_snapshot_processes(snapshot: &mut SystemSnapshot, max_procs: usize) {
    let orig_len = snapshot.processes.len();
    if orig_len <= max_procs {
        return;
    }

    let procs = &snapshot.processes;
    let by_pid: HashMap<u32, usize> = procs
        .iter()
        .enumerate()
        .map(|(idx, p)| (p.pid.get(), idx))
        .collect();

    let mut by_cpu: Vec<usize> = (0..orig_len).collect();
    by_cpu.sort_by(|&a, &b| compare_proc_by_cpu(procs, a, b));

    let mut keep = vec![false; orig_len];
    let mut kept_count = mark_lens_critical_processes(procs, &by_cpu, &mut keep);

    // Reserve dedicated multi-domain culprit quotas so 0%-CPU memory leaks, heavy disk I/O,
    // and high-VRAM workloads are never evicted by CPU-active peers during aged compaction.
    let domain_quota = (max_procs / 4).max(1);
    let mut scratch: Vec<usize> = (0..orig_len).collect();

    scratch.sort_by(|&a, &b| compare_proc_by_rss(procs, a, b));
    kept_count = mark_top_candidates(
        &scratch,
        domain_quota,
        max_procs,
        kept_count,
        &mut keep,
        |_| true,
    );

    scratch.sort_by(|&a, &b| compare_proc_by_io(procs, a, b));
    kept_count = mark_top_candidates(
        &scratch,
        domain_quota,
        max_procs,
        kept_count,
        &mut keep,
        |idx| procs.get(idx).is_some_and(|p| p.io_bytes_per_sec > 0),
    );

    scratch.sort_by(|&a, &b| compare_proc_by_vram(procs, a, b));
    kept_count = mark_top_candidates(
        &scratch,
        domain_quota,
        max_procs,
        kept_count,
        &mut keep,
        |idx| procs.get(idx).is_some_and(|p| p.vram.as_u64() > 0),
    );

    let _ = mark_top_candidates(&by_cpu, max_procs, max_procs, kept_count, &mut keep, |_| {
        true
    });

    retain_ancestor_chains(procs, &by_pid, &mut keep);

    let retained = keep.iter().filter(|&&selected| selected).count();
    let dropped = orig_len - retained;
    if dropped == 0 {
        return;
    }

    // On glibc, shrinking in place left nearly 40 MiB resident after a 900-frame backfill (#42).
    let mut compact = Vec::with_capacity(retained);
    for (process, selected) in snapshot.processes.drain(..).zip(keep) {
        if selected {
            compact.push(process);
        }
    }
    snapshot.processes = compact;
    snapshot.compacted_omitted_procs = snapshot
        .compacted_omitted_procs
        .saturating_add(u32::try_from(dropped).unwrap_or(u32::MAX));
}

fn mark_top_candidates(
    sorted_indices: &[usize],
    quota: usize,
    max_total: usize,
    mut kept_total: usize,
    keep: &mut [bool],
    predicate: impl Fn(usize) -> bool,
) -> usize {
    let mut picked_here = 0_usize;
    for &idx in sorted_indices {
        if kept_total >= max_total || picked_here >= quota {
            break;
        }
        if !predicate(idx) {
            continue;
        }
        picked_here = picked_here.saturating_add(1);
        if let Some(slot) = keep.get_mut(idx)
            && !*slot
        {
            *slot = true;
            kept_total = kept_total.saturating_add(1);
        }
    }
    kept_total
}

fn compare_proc_by_cpu(
    procs: &[crate::types::ProcessSample],
    a: usize,
    b: usize,
) -> std::cmp::Ordering {
    let (Some(pa), Some(pb)) = (procs.get(a), procs.get(b)) else {
        return std::cmp::Ordering::Equal;
    };
    pb.cpu_pct
        .cmp(&pa.cpu_pct)
        .then_with(|| pb.rss.cmp(&pa.rss))
        .then_with(|| pb.io_bytes_per_sec.cmp(&pa.io_bytes_per_sec))
        .then_with(|| pb.vram.cmp(&pa.vram))
        .then_with(|| pa.pid.cmp(&pb.pid))
}

fn compare_proc_by_rss(
    procs: &[crate::types::ProcessSample],
    a: usize,
    b: usize,
) -> std::cmp::Ordering {
    let (Some(pa), Some(pb)) = (procs.get(a), procs.get(b)) else {
        return std::cmp::Ordering::Equal;
    };
    pb.rss
        .cmp(&pa.rss)
        .then_with(|| pb.cpu_pct.cmp(&pa.cpu_pct))
        .then_with(|| pa.pid.cmp(&pb.pid))
}

fn compare_proc_by_io(
    procs: &[crate::types::ProcessSample],
    a: usize,
    b: usize,
) -> std::cmp::Ordering {
    let (Some(pa), Some(pb)) = (procs.get(a), procs.get(b)) else {
        return std::cmp::Ordering::Equal;
    };
    pb.io_bytes_per_sec
        .cmp(&pa.io_bytes_per_sec)
        .then_with(|| pb.cpu_pct.cmp(&pa.cpu_pct))
        .then_with(|| pb.rss.cmp(&pa.rss))
        .then_with(|| pa.pid.cmp(&pb.pid))
}

fn compare_proc_by_vram(
    procs: &[crate::types::ProcessSample],
    a: usize,
    b: usize,
) -> std::cmp::Ordering {
    let (Some(pa), Some(pb)) = (procs.get(a), procs.get(b)) else {
        return std::cmp::Ordering::Equal;
    };
    pb.vram
        .cmp(&pa.vram)
        .then_with(|| pb.cpu_pct.cmp(&pa.cpu_pct))
        .then_with(|| pb.rss.cmp(&pa.rss))
        .then_with(|| pa.pid.cmp(&pb.pid))
}

fn mark_lens_critical_processes(
    procs: &[crate::types::ProcessSample],
    ranked: &[usize],
    keep: &mut [bool],
) -> usize {
    let mut kept = 0_usize;
    let mut has_4g_vram = false;
    let mut has_2g_vram = false;
    let mut sessions: HashSet<&str> = HashSet::with_capacity(2);

    for &idx in ranked {
        let Some(p) = procs.get(idx) else {
            continue;
        };
        let mut need = false;
        let vram = p.vram.as_u64();
        if !has_4g_vram && vram >= FOUR_GIB_BYTES {
            has_4g_vram = true;
            has_2g_vram = true;
            need = true;
        } else if !has_2g_vram && vram >= TWO_GIB_BYTES {
            has_2g_vram = true;
            need = true;
        }
        if sessions.len() < 2
            && let Some(tag) = p.session_tag.as_deref()
            && sessions.insert(tag)
        {
            need = true;
        }
        if need
            && let Some(slot) = keep.get_mut(idx)
            && !*slot
        {
            *slot = true;
            kept = kept.saturating_add(1);
        }
        if has_4g_vram && has_2g_vram && sessions.len() >= 2 {
            break;
        }
    }
    kept
}

fn retain_ancestor_chains(
    procs: &[crate::types::ProcessSample],
    by_pid: &HashMap<u32, usize>,
    keep: &mut [bool],
) {
    let seeds: Vec<usize> = keep
        .iter()
        .enumerate()
        .filter_map(|(idx, &flag)| flag.then_some(idx))
        .collect();
    for start_idx in seeds {
        let mut cur_idx = start_idx;
        let mut hops = 0_usize;
        while hops < 32 {
            let Some(cur) = procs.get(cur_idx) else {
                break;
            };
            if cur.ppid <= 1 || cur.ppid == cur.pid.get() {
                break;
            }
            let Some(&parent_idx) = by_pid.get(&cur.ppid) else {
                break;
            };
            if let Some(slot) = keep.get_mut(parent_idx) {
                if *slot {
                    break;
                }
                *slot = true;
            }
            cur_idx = parent_idx;
            hops = hops.saturating_add(1);
        }
    }
}

/// Composite USE pressure score shared by ring-buffer spike jumps and incident reports.
#[must_use]
pub fn snapshot_pressure_score(s: &SystemSnapshot) -> f32 {
    let cpu_psi = s.cpu.psi.map_or(0.0, |p| {
        p.primary_some().value() + p.full_avg10.value() * 2.0
    });
    let irq_psi = s.cpu.irq_psi.map_or(0.0, |p| {
        p.some_avg10.map_or(0.0, crate::types::Percent::value) + p.full_avg10.value() * 2.0
    });
    let mem_psi = s.memory.psi.map_or(0.0, |p| {
        p.primary_some().value() + p.full_avg10.value() * 2.0
    });
    let io_psi = s.storage.psi.map_or(0.0, |p| {
        p.primary_some().value() + p.full_avg10.value() * 2.0
    });
    let await_penalty = (s.storage.await_ms.value() - 10.0).max(0.0) * 1.5;
    let gpu_throttle_penalty = if s.gpus.iter().any(|g| g.throttled) {
        100.0
    } else {
        0.0
    };
    let frame_penalty = s
        .frame
        .as_ref()
        .map_or(0.0, |f| (f.frametime_ms.value() - 10.0).max(0.0) * 3.0);

    let network = s
        .network
        .evidence
        .as_ref()
        .filter(|e| e.health == HealthState::Pressured && !e.recovering && e.age_ms == 0)
        .and_then(|e| e.interval.affected_pct())
        .map_or(0.0, crate::types::Percent::value);

    cpu_psi
        + network
        + irq_psi
        + mem_psi
        + io_psi
        + s.memory.pressure_pct.value() * 0.4
        + await_penalty
        + gpu_throttle_penalty
        + frame_penalty
}
