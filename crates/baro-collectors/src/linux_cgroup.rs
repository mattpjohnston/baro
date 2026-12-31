//! FD-cached Linux cgroup v2 collector capturing short-lived child workloads and OOM events.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};

use baro_core::types::{Bytes, CgroupSample, NonNegF32, PsiMetric};

use crate::linux::{ScratchBuffers, is_fd_exhausted};
use crate::parsers::{
    CgroupCpuStatRaw, CgroupIoStatRaw, CgroupMemEventsRaw, parse_cgroup_cpu_stat,
    parse_cgroup_io_stat_filtered, parse_cgroup_memory_events, parse_cgroup_u64, parse_psi,
};

const MAX_CGROUP_DEPTH: usize = 6;
const MAX_CGROUP_DIRS: usize = 512;
const MAX_SNAPSHOT_CGROUPS: usize = 32;
const MAX_LEAF_SNAPSHOT_CGROUPS: usize = 20;
const CGROUP_TREE_FULL_RESCAN_TICKS: u64 = 30;
const CGROUP_FRESH_MAX_WINDOW_SECS: f64 = 10.0;
const DORMANT_LEAF_CPU_TICKS: u64 = 5;
const DORMANT_IDLE_STREAK_THRESHOLD: u64 = 5;
const HOT_SECONDARY_CGROUPS: usize = 16;
const HOT_SECONDARY_FD_CAP: usize = HOT_SECONDARY_CGROUPS * 3;
const HOT_SLOW_SECONDARY_TICKS: u64 = 5;
const NON_HOT_SECONDARY_TICKS: u64 = 15;
const CGROUP_MISSING_RECHECK_TICKS: u64 = 60;
const CGROUP_MOUNT_RECHECK_TICKS: u64 = 60;

const IDX_MEM_CURRENT: usize = 0;
const IDX_MEM_PEAK: usize = 1;
const IDX_MEM_PRESSURE: usize = 2;
const IDX_MEM_EVENTS: usize = 3;
const IDX_IO_STAT: usize = 4;

#[derive(Debug, Clone)]
struct CachedDir {
    nlink: u64,
    mtime: i64,
    mtime_nsec: i64,
    children: Vec<PathBuf>,
    last_verified_at: Instant,
}

#[derive(Debug, Clone)]
struct CgroupState {
    rel_path: Arc<str>,
    is_leaf: bool,
    slot_hash: u64,
    prev_cpu: Option<(CgroupCpuStatRaw, Instant)>,
    prev_io: Option<(CgroupIoStatRaw, Instant)>,
    prev_events: Option<CgroupMemEventsRaw>,
    last_memory_current: u64,
    last_memory_peak: Option<u64>,
    last_memory_psi: Option<PsiMetric>,
    last_io_read_bps: u64,
    last_io_write_bps: u64,
    idle_streak: u64,
    was_active_or_pressured: bool,
    missing_until_tick: [u64; 5],
}

impl CgroupState {
    fn new(rel_path: Arc<str>, is_leaf: bool) -> Self {
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        for &b in rel_path.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            rel_path,
            is_leaf,
            slot_hash: h,
            prev_cpu: None,
            prev_io: None,
            prev_events: None,
            last_memory_current: 0,
            last_memory_peak: None,
            last_memory_psi: None,
            last_io_read_bps: 0,
            last_io_write_bps: 0,
            idle_streak: 0,
            was_active_or_pressured: false,
            missing_until_tick: [0; 5],
        }
    }

    fn is_missing(&self, idx: usize, tick: u64) -> bool {
        self.missing_until_tick
            .get(idx)
            .is_some_and(|&until| tick < until)
    }

    fn mark_missing(&mut self, idx: usize, tick: u64) {
        if let Some(slot) = self.missing_until_tick.get_mut(idx) {
            *slot = tick.saturating_add(CGROUP_MISSING_RECHECK_TICKS);
        }
    }

    fn clear_missing(&mut self, idx: usize) {
        if let Some(slot) = self.missing_until_tick.get_mut(idx) {
            *slot = 0;
        }
    }
}

struct DiscoveredCgroup {
    dir: PathBuf,
    is_leaf: bool,
    fresh_dt_secs: Option<f64>,
}

#[derive(Clone, Copy, PartialEq)]
enum CgroupEntryKind {
    Existing,
    New,
    FreshScope { dt_secs: f64 },
}

impl CgroupEntryKind {
    const fn is_new(self) -> bool {
        !matches!(self, Self::Existing)
    }

    const fn fresh_dt_secs(self) -> Option<f64> {
        match self {
            Self::FreshScope { dt_secs } => Some(dt_secs),
            Self::Existing | Self::New => None,
        }
    }
}

struct PassOneEntry {
    dir: PathBuf,
    is_leaf: bool,
    kind: CgroupEntryKind,
    cpu_delta_usec: u64,
    cpu_pct: NonNegF32,
    cpu_throttled_pct: Option<NonNegF32>,
    slot_hash: u64,
    was_active_or_pressured: bool,
}

/// FD-cached Linux cgroup v2 collector that polls `cpu.stat` at 1 Hz for active/parent cgroups
/// and every 5 ticks (losslessly via cumulative `usage_usec`) for dormant leaves.
pub(crate) struct CgroupV2Collector {
    root: PathBuf,
    cpu_fd_cap: usize,
    hot_fd_cap: usize,
    mount_available: bool,
    last_mount_check_tick: u64,
    last_full_scan_tick: u64,
    last_internal_shed_tick: u64,
    prev_tree_truncated: bool,
    dir_cache: HashMap<PathBuf, CachedDir>,
    known_leaves: HashSet<PathBuf>,
    missing_cpu_stat_until: HashMap<PathBuf, u64>,
    states: HashMap<PathBuf, CgroupState>,
    cpu_fds: HashMap<PathBuf, File>,
    secondary_fds: HashMap<(PathBuf, usize), File>,
}

impl std::fmt::Debug for CgroupV2Collector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CgroupV2Collector")
            .field("mount_available", &self.mount_available)
            .field("states", &self.states.len())
            .field("cpu_fds", &self.cpu_fds.len())
            .field("secondary_fds", &self.secondary_fds.len())
            .finish_non_exhaustive()
    }
}

const fn split_cgroup_fd_caps(fd_cap: usize) -> (usize, usize) {
    let hot_fd_cap = if fd_cap >= 96 {
        HOT_SECONDARY_FD_CAP
    } else {
        0
    };
    let cpu_fd_cap = fd_cap.saturating_sub(hot_fd_cap);
    (cpu_fd_cap, hot_fd_cap)
}

struct SecondaryFdCtx<'a> {
    fds: Option<&'a mut HashMap<(PathBuf, usize), File>>,
    cap: usize,
    exhausted: bool,
}

impl CgroupV2Collector {
    pub(crate) fn new(fd_cap: usize) -> Self {
        Self::with_root(PathBuf::from("/sys/fs/cgroup"), fd_cap)
    }

    pub(crate) fn with_root(root: PathBuf, fd_cap: usize) -> Self {
        let mount_available = root.join("cgroup.controllers").exists();
        let (cpu_fd_cap, hot_fd_cap) = split_cgroup_fd_caps(fd_cap);
        Self {
            root,
            cpu_fd_cap,
            hot_fd_cap,
            mount_available,
            last_mount_check_tick: 0,
            last_full_scan_tick: 0,
            last_internal_shed_tick: 0,
            prev_tree_truncated: false,
            dir_cache: HashMap::new(),
            known_leaves: HashSet::new(),
            missing_cpu_stat_until: HashMap::new(),
            states: HashMap::new(),
            cpu_fds: HashMap::new(),
            secondary_fds: HashMap::new(),
        }
    }

    pub(crate) fn shed_fds(&mut self, new_fd_cap: usize) {
        self.cpu_fds.clear();
        self.secondary_fds.clear();
        let current_total = self.cpu_fd_cap.saturating_add(self.hot_fd_cap);
        (self.cpu_fd_cap, self.hot_fd_cap) = split_cgroup_fd_caps(new_fd_cap.min(current_total));
    }

    fn shed_fds_internal(&mut self, tick: u64) {
        self.cpu_fds.clear();
        self.secondary_fds.clear();
        if self.last_internal_shed_tick != tick {
            self.last_internal_shed_tick = tick;
            let current_total = self.cpu_fd_cap.saturating_add(self.hot_fd_cap);
            (self.cpu_fd_cap, self.hot_fd_cap) = split_cgroup_fd_caps(current_total / 2);
        }
    }

    #[cfg(test)]
    fn tracked_count(&self) -> usize {
        self.states.len()
    }

    #[cfg(test)]
    fn cached_fd_count(&self) -> usize {
        self.cpu_fds.len()
    }

    #[cfg(test)]
    fn cached_secondary_fd_count(&self) -> usize {
        self.secondary_fds.len()
    }

    pub(crate) fn collect(
        &mut self,
        tick: u64,
        host_oom_delta: u64,
        allowed_io_devs: Option<&[(u32, u32)]>,
        now: Instant,
        scratch: &mut ScratchBuffers,
    ) -> Vec<CgroupSample> {
        if !self.check_mount(tick) {
            return Vec::new();
        }
        let full_rescan = tick <= 1
            || tick.saturating_sub(self.last_full_scan_tick) >= CGROUP_TREE_FULL_RESCAN_TICKS;
        if full_rescan {
            self.last_full_scan_tick = tick;
        }
        let discovered = self.discover_tree(tick, full_rescan, now);
        let live_set: HashSet<PathBuf> = discovered.iter().map(|d| d.dir.clone()).collect();
        self.states.retain(|p, _| live_set.contains(p));
        self.cpu_fds.retain(|p, _| live_set.contains(p));
        self.secondary_fds.retain(|(p, _), _| live_set.contains(p));
        self.known_leaves.retain(|p| live_set.contains(p));
        self.missing_cpu_stat_until
            .retain(|p, _| live_set.contains(p));
        self.dir_cache
            .retain(|p, _| p == &self.root || live_set.contains(p));

        // Pass 1: poll `cpu.stat` (1 Hz for parents/new/active leaves; every 5 ticks for dormant leaves).
        let mut pass_one = Vec::with_capacity(discovered.len());
        for entry in discovered {
            if let Some(item) = self.poll_cpu_pass(&entry, tick, now, scratch) {
                pass_one.push(item);
            }
        }

        // Pass 2: select top hot cgroups for FD-cached secondary reads; stagger non-hot cgroups.
        let hot_flags = select_hot_flags(&pass_one, HOT_SECONDARY_CGROUPS);
        let hot_dirs: HashSet<&Path> = pass_one
            .iter()
            .zip(hot_flags.iter())
            .filter_map(|(item, &is_hot)| is_hot.then_some(item.dir.as_path()))
            .collect();
        self.secondary_fds
            .retain(|(p, _), _| hot_dirs.contains(p.as_path()));
        drop(hot_dirs);

        let mut samples = Vec::with_capacity(pass_one.len().min(MAX_SNAPSHOT_CGROUPS * 2));
        for (item, is_hot) in pass_one.iter().zip(hot_flags) {
            if let Some(sample) = self.poll_secondary_pass(
                item,
                is_hot,
                tick,
                host_oom_delta,
                allowed_io_devs,
                now,
                scratch,
            ) {
                samples.push(sample);
            }
        }
        select_top_cgroups(samples, MAX_SNAPSHOT_CGROUPS)
    }

    fn check_mount(&mut self, tick: u64) -> bool {
        if self.mount_available {
            return true;
        }
        if tick.saturating_sub(self.last_mount_check_tick) >= CGROUP_MOUNT_RECHECK_TICKS {
            self.last_mount_check_tick = tick;
            self.mount_available = self.root.join("cgroup.controllers").exists();
        }
        self.mount_available
    }

    fn discover_tree(
        &mut self,
        tick: u64,
        full_rescan: bool,
        now: Instant,
    ) -> Vec<DiscoveredCgroup> {
        let can_mark_fresh = !self.prev_tree_truncated && tick > 1;
        let mut out = Vec::new();
        let mut queue = Vec::with_capacity(64);
        queue.push((self.root.clone(), 0_usize, None::<f64>));
        let mut visited = 0_usize;
        let mut truncated = false;

        while let Some((dir, depth, dir_fresh_dt)) = queue.pop() {
            if visited >= MAX_CGROUP_DIRS {
                truncated = true;
                break;
            }
            // Skip per-tick statx on known leaves between full rescans; leaf removal updates the
            // parent's (nlink, mtime, mtime_nsec) and periodic full rescans detect new children.
            if !full_rescan && depth > 0 && self.known_leaves.contains(&dir) {
                visited = visited.saturating_add(1);
                out.push(DiscoveredCgroup {
                    dir,
                    is_leaf: true,
                    fresh_dt_secs: None,
                });
                continue;
            }
            let Ok(meta) = fs::metadata(&dir) else {
                let _ = self.dir_cache.remove(&dir);
                let _ = self.known_leaves.remove(&dir);
                continue;
            };
            let meta_key = (meta.nlink(), meta.mtime(), meta.mtime_nsec());
            let children_opt = if depth >= MAX_CGROUP_DEPTH {
                Some(Vec::new())
            } else {
                self.read_children_cached(
                    &dir,
                    meta_key,
                    dir_fresh_dt,
                    can_mark_fresh,
                    full_rescan,
                    now,
                )
            };
            let is_leaf = children_opt.as_ref().is_some_and(Vec::is_empty);
            if depth > 0 {
                if let Some(ref children) = children_opt {
                    if children.is_empty() {
                        let _ = self.known_leaves.insert(dir.clone());
                    } else {
                        let _ = self.known_leaves.remove(&dir);
                    }
                } else {
                    let _ = self.known_leaves.remove(&dir);
                }
                visited = visited.saturating_add(1);
                out.push(DiscoveredCgroup {
                    dir,
                    is_leaf,
                    fresh_dt_secs: dir_fresh_dt,
                });
            }
            if depth < MAX_CGROUP_DEPTH
                && let Some(children) = children_opt
            {
                for (child, child_fresh_dt) in children.into_iter().rev() {
                    queue.push((child, depth + 1, child_fresh_dt));
                }
            }
        }
        self.prev_tree_truncated = truncated;
        out
    }

    fn read_children_cached(
        &mut self,
        dir: &Path,
        meta_key: (u64, i64, i64),
        dir_fresh_dt: Option<f64>,
        can_mark_fresh: bool,
        full_rescan: bool,
        now: Instant,
    ) -> Option<Vec<(PathBuf, Option<f64>)>> {
        let (nlink, mtime, mtime_nsec) = meta_key;
        // On POSIX/kernfs, `nlink == 2` guarantees zero subdirectories; `nlink == 1` (e.g. btrfs)
        // never carries subdirectory counts so we fall through and scan safely.
        if nlink == 2 {
            let _ = self.dir_cache.remove(dir);
            return Some(Vec::new());
        }
        let metadata_unchanged = nlink > 2
            && self.dir_cache.get(dir).is_some_and(|cached| {
                cached.nlink == nlink && cached.mtime == mtime && cached.mtime_nsec == mtime_nsec
            });
        if !full_rescan
            && metadata_unchanged
            && let Some(cached) = self.dir_cache.get_mut(dir)
        {
            cached.last_verified_at = now;
            return Some(
                cached
                    .children
                    .iter()
                    .map(|child| (child.clone(), None))
                    .collect(),
            );
        }

        let Ok(read_dir) = fs::read_dir(dir) else {
            // Never cache a failed listing (e.g. EMFILE) as empty; drop it so recovery starts
            // baseline-only instead of marking every existing child fresh.
            let _ = self.dir_cache.remove(dir);
            return None;
        };
        let mut children = Vec::new();
        for entry in read_dir.flatten() {
            if entry.file_name().as_bytes().ends_with(b".mount") {
                continue;
            }
            if let Ok(ft) = entry.file_type()
                && ft.is_dir()
            {
                children.push(entry.path());
            }
        }
        children.sort();
        // Freshness comes solely from observed absence in the parent's previous listing (never
        // kernfs `ctime`, which reflects first inode lookup rather than cgroup creation time).
        let prev_entry = self.dir_cache.get(dir);
        let result = children
            .iter()
            .map(|child| {
                let fresh_dt = if !can_mark_fresh {
                    None
                } else if dir_fresh_dt.is_some() {
                    dir_fresh_dt
                } else if !metadata_unchanged
                    && let Some(prev) = prev_entry
                    && prev.children.binary_search(child).is_err()
                {
                    let dt = now.duration_since(prev.last_verified_at).as_secs_f64();
                    (0.001..=CGROUP_FRESH_MAX_WINDOW_SECS)
                        .contains(&dt)
                        .then_some(dt)
                } else {
                    None
                };
                (child.clone(), fresh_dt)
            })
            .collect();
        let _ = self.dir_cache.insert(
            dir.to_path_buf(),
            CachedDir {
                nlink,
                mtime,
                mtime_nsec,
                children,
                last_verified_at: now,
            },
        );
        Some(result)
    }

    fn poll_cpu_pass(
        &mut self,
        entry: &DiscoveredCgroup,
        tick: u64,
        now: Instant,
        scratch: &mut ScratchBuffers,
    ) -> Option<PassOneEntry> {
        let is_new = !self.states.contains_key(&entry.dir);
        if !is_new && let Some(state) = self.states.get_mut(&entry.dir) {
            state.is_leaf = entry.is_leaf;
            let is_dormant_leaf =
                entry.is_leaf && state.idle_streak >= DORMANT_IDLE_STREAK_THRESHOLD;
            let dormant_due = tick
                .wrapping_add(state.slot_hash)
                .is_multiple_of(DORMANT_LEAF_CPU_TICKS);
            if is_dormant_leaf && !dormant_due {
                let throttled = state
                    .prev_cpu
                    .and_then(|(prev_stat, _)| prev_stat.throttled_usec.map(|_| NonNegF32::ZERO));
                return Some(PassOneEntry {
                    dir: entry.dir.clone(),
                    is_leaf: entry.is_leaf,
                    kind: CgroupEntryKind::Existing,
                    cpu_delta_usec: 0,
                    cpu_pct: NonNegF32::ZERO,
                    cpu_throttled_pct: throttled,
                    slot_hash: state.slot_hash,
                    was_active_or_pressured: state.was_active_or_pressured,
                });
            }
        }

        let cpu_raw = self.read_cpu_stat(&entry.dir, tick, scratch)?;
        let kind = if is_new {
            entry.fresh_dt_secs.map_or(CgroupEntryKind::New, |dt_secs| {
                CgroupEntryKind::FreshScope { dt_secs }
            })
        } else {
            CgroupEntryKind::Existing
        };

        let rel_path = is_new.then(|| make_rel_path(&self.root, &entry.dir));
        let state = self.states.entry(entry.dir.clone()).or_insert_with(|| {
            let path = rel_path.unwrap_or_else(|| make_rel_path(&self.root, &entry.dir));
            CgroupState::new(Arc::from(path.as_str()), entry.is_leaf)
        });
        state.is_leaf = entry.is_leaf;

        let (cpu_delta_usec, cpu_pct, cpu_throttled_pct) =
            compute_cpu_rate(state.prev_cpu, cpu_raw, kind.fresh_dt_secs(), now);
        state.prev_cpu = Some((cpu_raw, now));
        if cpu_delta_usec > 0 {
            state.idle_streak = 0;
        } else {
            state.idle_streak = state.idle_streak.saturating_add(1);
        }

        Some(PassOneEntry {
            dir: entry.dir.clone(),
            is_leaf: entry.is_leaf,
            kind,
            cpu_delta_usec,
            cpu_pct,
            cpu_throttled_pct,
            slot_hash: state.slot_hash,
            was_active_or_pressured: state.was_active_or_pressured,
        })
    }

    // REASON(2026-12-31): Pass 2 threads hot selection, tick cadence, host OOM flag, device filter, and shared scratch buffers.
    #[expect(clippy::too_many_arguments)]
    fn poll_secondary_pass(
        &mut self,
        item: &PassOneEntry,
        is_hot: bool,
        tick: u64,
        host_oom_delta: u64,
        allowed_io_devs: Option<&[(u32, u32)]>,
        now: Instant,
        scratch: &mut ScratchBuffers,
    ) -> Option<CgroupSample> {
        let state = self.states.get_mut(&item.dir)?;
        let mut oom_kills_delta = 0_u64;
        let mut memory_high_events_delta = 0_u64;
        let mut memory_max_events_delta = 0_u64;
        let fresh_dt_secs = item.kind.fresh_dt_secs();
        let exhausted = if is_hot {
            let slow_due = item.kind.is_new()
                || tick
                    .wrapping_add(item.slot_hash)
                    .is_multiple_of(HOT_SLOW_SECONDARY_TICKS);
            let mut fd_ctx = SecondaryFdCtx {
                fds: Some(&mut self.secondary_fds),
                cap: self.hot_fd_cap,
                exhausted: false,
            };
            read_hot_secondary_counters(
                &item.dir,
                state,
                &mut fd_ctx,
                tick,
                slow_due,
                fresh_dt_secs,
                allowed_io_devs,
                now,
                scratch,
                &mut oom_kills_delta,
                &mut memory_high_events_delta,
                &mut memory_max_events_delta,
            );
            fd_ctx.exhausted
        } else {
            let staggered_due = tick
                .wrapping_add(item.slot_hash)
                .is_multiple_of(NON_HOT_SECONDARY_TICKS);
            let mut fd_ctx = SecondaryFdCtx {
                fds: None,
                cap: 0,
                exhausted: false,
            };
            if staggered_due || tick == 1 {
                read_secondary_counters_uncached(
                    &item.dir,
                    state,
                    &mut fd_ctx,
                    tick,
                    fresh_dt_secs,
                    allowed_io_devs,
                    now,
                    scratch,
                    &mut oom_kills_delta,
                    &mut memory_high_events_delta,
                    &mut memory_max_events_delta,
                );
            } else if host_oom_delta > 0 {
                read_memory_events(
                    &item.dir,
                    state,
                    &mut fd_ctx,
                    tick,
                    fresh_dt_secs.is_some(),
                    scratch,
                    &mut oom_kills_delta,
                    &mut memory_high_events_delta,
                    &mut memory_max_events_delta,
                );
            }
            fd_ctx.exhausted
        };

        let sample = build_cgroup_sample(
            state,
            item,
            (
                oom_kills_delta,
                memory_high_events_delta,
                memory_max_events_delta,
            ),
        );
        if exhausted {
            self.shed_fds_internal(tick);
        }
        sample
    }

    fn read_cpu_stat(
        &mut self,
        dir: &Path,
        tick: u64,
        scratch: &mut ScratchBuffers,
    ) -> Option<CgroupCpuStatRaw> {
        if self
            .missing_cpu_stat_until
            .get(dir)
            .is_some_and(|&until| tick < until)
        {
            return None;
        }
        let cache_hit = self
            .cpu_fds
            .get(dir)
            .is_some_and(|file| scratch.fill_small_str_at_zero(file).is_ok());
        if cache_hit && let Some(parsed) = parse_cgroup_cpu_stat(scratch.text()) {
            return Some(parsed);
        }
        let _ = self.cpu_fds.remove(dir);
        let path = dir.join("cpu.stat");
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) => {
                if is_fd_exhausted(&err) {
                    self.shed_fds_internal(tick);
                } else if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::PermissionDenied
                ) {
                    let _ = self.missing_cpu_stat_until.insert(
                        dir.to_path_buf(),
                        tick.saturating_add(CGROUP_MISSING_RECHECK_TICKS),
                    );
                }
                return None;
            }
        };
        if scratch.fill_small_str_at_zero(&file).is_err() {
            let _ = self.missing_cpu_stat_until.insert(
                dir.to_path_buf(),
                tick.saturating_add(CGROUP_MISSING_RECHECK_TICKS),
            );
            return None;
        }
        let Some(parsed) = parse_cgroup_cpu_stat(scratch.text()) else {
            let _ = self.missing_cpu_stat_until.insert(
                dir.to_path_buf(),
                tick.saturating_add(CGROUP_MISSING_RECHECK_TICKS),
            );
            return None;
        };
        let _ = self.missing_cpu_stat_until.remove(dir);
        if self.cpu_fds.len() < self.cpu_fd_cap {
            let _ = self.cpu_fds.insert(dir.to_path_buf(), file);
        }
        Some(parsed)
    }
}

fn build_cgroup_sample(
    state: &mut CgroupState,
    item: &PassOneEntry,
    event_deltas: (u64, u64, u64),
) -> Option<CgroupSample> {
    let (oom_kills_delta, memory_high_events_delta, memory_max_events_delta) = event_deltas;
    let pressured = oom_kills_delta > 0
        || memory_high_events_delta > 0
        || memory_max_events_delta > 0
        || state
            .last_memory_psi
            .is_some_and(|p| p.primary_some().value() >= 5.0 || p.full_avg10.value() >= 1.0);
    state.was_active_or_pressured = item.cpu_delta_usec > 0
        || pressured
        || state.last_io_read_bps > 0
        || state.last_io_write_bps > 0;

    let has_signal = pressured
        || item.cpu_pct.value() > 0.0
        || state.last_io_read_bps > 0
        || state.last_io_write_bps > 0
        || state.last_memory_current > 0;
    has_signal.then(|| CgroupSample {
        path: Arc::clone(&state.rel_path),
        cpu_pct: item.cpu_pct,
        cpu_throttled_pct: item.cpu_throttled_pct,
        memory_current: Bytes(state.last_memory_current),
        memory_peak: state.last_memory_peak.map(Bytes),
        memory_psi: state.last_memory_psi,
        io_read_bytes_per_sec: state.last_io_read_bps,
        io_write_bytes_per_sec: state.last_io_write_bps,
        oom_kills_delta,
        memory_high_events_delta,
        memory_max_events_delta,
        is_leaf: item.is_leaf,
    })
}

fn select_hot_flags(entries: &[PassOneEntry], limit: usize) -> Vec<bool> {
    let mut flags = vec![false; entries.len()];
    if entries.len() <= limit {
        flags.fill(true);
        return flags;
    }
    let mut ranked: Vec<(usize, &PassOneEntry)> = entries.iter().enumerate().collect();
    ranked.sort_by(|&(_, ea), &(_, eb)| {
        eb.kind
            .is_new()
            .cmp(&ea.kind.is_new())
            .then_with(|| eb.cpu_delta_usec.cmp(&ea.cpu_delta_usec))
            .then_with(|| eb.was_active_or_pressured.cmp(&ea.was_active_or_pressured))
            .then_with(|| ea.dir.cmp(&eb.dir))
    });
    for (idx, _) in ranked.into_iter().take(limit) {
        if let Some(slot) = flags.get_mut(idx) {
            *slot = true;
        }
    }
    flags
}

fn make_rel_path(root: &Path, dir: &Path) -> String {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    let mut s = String::from("/");
    s.push_str(&rel.to_string_lossy());
    s
}

fn compute_cpu_rate(
    prev: Option<(CgroupCpuStatRaw, Instant)>,
    cur: CgroupCpuStatRaw,
    fresh_dt_secs: Option<f64>,
    now: Instant,
) -> (u64, NonNegF32, Option<NonNegF32>) {
    if let Some((prev_stat, prev_at)) = prev {
        let dt_usec = now.duration_since(prev_at).as_secs_f64() * 1_000_000.0;
        let d_usage = cur.usage_usec.saturating_sub(prev_stat.usage_usec);
        let cpu_pct = if dt_usec > 1_000.0 {
            NonNegF32::new(((d_usage as f64 / dt_usec) * 100.0) as f32)
        } else {
            NonNegF32::ZERO
        };
        let throttled = match (prev_stat.throttled_usec, cur.throttled_usec) {
            (Some(p), Some(c)) if dt_usec > 1_000.0 => {
                let d_thr = c.saturating_sub(p);
                Some(NonNegF32::new(((d_thr as f64 / dt_usec) * 100.0) as f32))
            }
            (_, Some(_)) => Some(NonNegF32::ZERO),
            _ => None,
        };
        (d_usage, cpu_pct, throttled)
    } else if let Some(dt_secs) = fresh_dt_secs {
        // Scope was absent in its parent's prior listing; normalize cumulative usage over that exact dt.
        let dt_scale = dt_secs * 10_000.0;
        let cpu_pct = NonNegF32::new((cur.usage_usec as f64 / dt_scale) as f32);
        let throttled = cur
            .throttled_usec
            .map(|t| NonNegF32::new((t as f64 / dt_scale) as f32));
        (cur.usage_usec, cpu_pct, throttled)
    } else {
        (
            0,
            NonNegF32::ZERO,
            cur.throttled_usec.map(|_| NonNegF32::ZERO),
        )
    }
}

fn read_cgroup_file_cached<'a>(
    dir: &Path,
    filename: &str,
    idx: usize,
    state: &mut CgroupState,
    fd_ctx: &mut SecondaryFdCtx<'_>,
    tick: u64,
    scratch: &'a mut ScratchBuffers,
) -> Option<&'a str> {
    if state.is_missing(idx, tick) {
        return None;
    }
    if let Some(fds_map) = fd_ctx.fds.as_deref_mut() {
        let key = (dir.to_path_buf(), idx);
        let cache_hit = fds_map
            .get(&key)
            .is_some_and(|file| scratch.fill_small_str_at_zero(file).is_ok());
        if cache_hit {
            state.clear_missing(idx);
            return Some(scratch.text());
        }
        let _ = fds_map.remove(&key);
        let path = dir.join(filename);
        let file = match File::open(path) {
            Ok(f) => f,
            Err(err) => {
                if is_fd_exhausted(&err) {
                    fds_map.clear();
                    fd_ctx.exhausted = true;
                } else if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::PermissionDenied
                ) {
                    state.mark_missing(idx, tick);
                }
                return None;
            }
        };
        if scratch.fill_small_str_at_zero(&file).is_err() {
            state.mark_missing(idx, tick);
            return None;
        }
        state.clear_missing(idx);
        if fd_ctx.cap > 0 && fds_map.len() < fd_ctx.cap {
            let _ = fds_map.insert(key, file);
        }
        return Some(scratch.text());
    }
    let path = dir.join(filename);
    match File::open(path) {
        Ok(file) => {
            if scratch.fill_small_str_at_zero(&file).is_ok() {
                state.clear_missing(idx);
                Some(scratch.text())
            } else {
                state.mark_missing(idx, tick);
                None
            }
        }
        Err(err) => {
            if is_fd_exhausted(&err) {
                fd_ctx.exhausted = true;
            } else if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) {
                state.mark_missing(idx, tick);
            }
            None
        }
    }
}

// REASON(2026-12-31): Updating memory.events deltas shares optional FD cache and scratch buffers.
#[expect(clippy::too_many_arguments)]
fn read_memory_events(
    dir: &Path,
    state: &mut CgroupState,
    fd_ctx: &mut SecondaryFdCtx<'_>,
    tick: u64,
    fresh_scope: bool,
    scratch: &mut ScratchBuffers,
    oom_kills_delta: &mut u64,
    memory_high_events_delta: &mut u64,
    memory_max_events_delta: &mut u64,
) {
    if let Some(text) = read_cgroup_file_cached(
        dir,
        "memory.events",
        IDX_MEM_EVENTS,
        state,
        fd_ctx,
        tick,
        scratch,
    ) {
        let ev = parse_cgroup_memory_events(text);
        if let Some(prev) = state.prev_events {
            *oom_kills_delta = ev.oom_kill.saturating_sub(prev.oom_kill);
            *memory_high_events_delta = ev.high.saturating_sub(prev.high);
            *memory_max_events_delta = ev.max.saturating_sub(prev.max);
        } else if fresh_scope {
            *oom_kills_delta = ev.oom_kill;
            *memory_high_events_delta = ev.high;
            *memory_max_events_delta = ev.max;
        }
        state.prev_events = Some(ev);
    }
}

// REASON(2026-12-31): Updating io.stat throughput shares optional FD cache, device filter, and interval dt calculation.
#[expect(clippy::too_many_arguments)]
fn read_io_stat(
    dir: &Path,
    state: &mut CgroupState,
    fd_ctx: &mut SecondaryFdCtx<'_>,
    tick: u64,
    fresh_dt_secs: Option<f64>,
    allowed_io_devs: Option<&[(u32, u32)]>,
    now: Instant,
    scratch: &mut ScratchBuffers,
) {
    if let Some(text) =
        read_cgroup_file_cached(dir, "io.stat", IDX_IO_STAT, state, fd_ctx, tick, scratch)
    {
        let io = parse_cgroup_io_stat_filtered(text, allowed_io_devs);
        if let Some((prev, prev_at)) = state.prev_io {
            let dt = now.duration_since(prev_at).as_secs_f64();
            if dt > 0.001 {
                state.last_io_read_bps =
                    (io.read_bytes.saturating_sub(prev.read_bytes) as f64 / dt) as u64;
                state.last_io_write_bps =
                    (io.write_bytes.saturating_sub(prev.write_bytes) as f64 / dt) as u64;
            }
        } else if let Some(dt_secs) = fresh_dt_secs {
            state.last_io_read_bps = (io.read_bytes as f64 / dt_secs) as u64;
            state.last_io_write_bps = (io.write_bytes as f64 / dt_secs) as u64;
        }
        state.prev_io = Some((io, now));
    }
}

// REASON(2026-12-31): Hot secondary reads cache the 3 1 Hz files and throttle slow peak/pressure files together.
#[expect(clippy::too_many_arguments)]
fn read_hot_secondary_counters(
    dir: &Path,
    state: &mut CgroupState,
    fd_ctx: &mut SecondaryFdCtx<'_>,
    tick: u64,
    slow_due: bool,
    fresh_dt_secs: Option<f64>,
    allowed_io_devs: Option<&[(u32, u32)]>,
    now: Instant,
    scratch: &mut ScratchBuffers,
    oom_kills_delta: &mut u64,
    memory_high_events_delta: &mut u64,
    memory_max_events_delta: &mut u64,
) {
    if let Some(text) = read_cgroup_file_cached(
        dir,
        "memory.current",
        IDX_MEM_CURRENT,
        state,
        fd_ctx,
        tick,
        scratch,
    ) {
        state.last_memory_current = parse_cgroup_u64(text).unwrap_or(0);
    }
    if slow_due {
        let mut uncached_ctx = SecondaryFdCtx {
            fds: None,
            cap: 0,
            exhausted: false,
        };
        if let Some(text) = read_cgroup_file_cached(
            dir,
            "memory.peak",
            IDX_MEM_PEAK,
            state,
            &mut uncached_ctx,
            tick,
            scratch,
        ) {
            state.last_memory_peak = parse_cgroup_u64(text);
        }
        if let Some(text) = read_cgroup_file_cached(
            dir,
            "memory.pressure",
            IDX_MEM_PRESSURE,
            state,
            &mut uncached_ctx,
            tick,
            scratch,
        ) {
            state.last_memory_psi = parse_psi(text);
        }
        fd_ctx.exhausted |= uncached_ctx.exhausted;
    }
    read_memory_events(
        dir,
        state,
        fd_ctx,
        tick,
        fresh_dt_secs.is_some(),
        scratch,
        oom_kills_delta,
        memory_high_events_delta,
        memory_max_events_delta,
    );
    read_io_stat(
        dir,
        state,
        fd_ctx,
        tick,
        fresh_dt_secs,
        allowed_io_devs,
        now,
        scratch,
    );
}

// REASON(2026-12-31): Updating secondary cgroup counters together avoids redundant path checks and allocations.
#[expect(clippy::too_many_arguments)]
fn read_secondary_counters_uncached(
    dir: &Path,
    state: &mut CgroupState,
    fd_ctx: &mut SecondaryFdCtx<'_>,
    tick: u64,
    fresh_dt_secs: Option<f64>,
    allowed_io_devs: Option<&[(u32, u32)]>,
    now: Instant,
    scratch: &mut ScratchBuffers,
    oom_kills_delta: &mut u64,
    memory_high_events_delta: &mut u64,
    memory_max_events_delta: &mut u64,
) {
    if let Some(text) = read_cgroup_file_cached(
        dir,
        "memory.current",
        IDX_MEM_CURRENT,
        state,
        fd_ctx,
        tick,
        scratch,
    ) {
        state.last_memory_current = parse_cgroup_u64(text).unwrap_or(0);
    }
    if let Some(text) = read_cgroup_file_cached(
        dir,
        "memory.peak",
        IDX_MEM_PEAK,
        state,
        fd_ctx,
        tick,
        scratch,
    ) {
        state.last_memory_peak = parse_cgroup_u64(text);
    }
    if let Some(text) = read_cgroup_file_cached(
        dir,
        "memory.pressure",
        IDX_MEM_PRESSURE,
        state,
        fd_ctx,
        tick,
        scratch,
    ) {
        state.last_memory_psi = parse_psi(text);
    }
    read_memory_events(
        dir,
        state,
        fd_ctx,
        tick,
        fresh_dt_secs.is_some(),
        scratch,
        oom_kills_delta,
        memory_high_events_delta,
        memory_max_events_delta,
    );
    read_io_stat(
        dir,
        state,
        fd_ctx,
        tick,
        fresh_dt_secs,
        allowed_io_devs,
        now,
        scratch,
    );
}

fn cgroup_is_pressured(cg: &CgroupSample) -> bool {
    cg.oom_kills_delta > 0
        || cg.memory_high_events_delta > 0
        || cg.memory_max_events_delta > 0
        || cg
            .memory_psi
            .is_some_and(|p| p.primary_some().value() >= 5.0 || p.full_avg10.value() >= 1.0)
}

fn cmp_cgroup_activity(a: &CgroupSample, b: &CgroupSample) -> std::cmp::Ordering {
    b.cpu_pct
        .cmp(&a.cpu_pct)
        .then_with(|| {
            b.io_read_bytes_per_sec
                .saturating_add(b.io_write_bytes_per_sec)
                .cmp(
                    &a.io_read_bytes_per_sec
                        .saturating_add(a.io_write_bytes_per_sec),
                )
        })
        .then_with(|| b.memory_current.cmp(&a.memory_current))
        .then_with(|| a.path.cmp(&b.path))
}

fn select_top_cgroups(mut samples: Vec<CgroupSample>, limit: usize) -> Vec<CgroupSample> {
    if samples.len() <= limit {
        samples.sort_by(|a, b| {
            cgroup_is_pressured(b)
                .cmp(&cgroup_is_pressured(a))
                .then_with(|| b.oom_kills_delta.cmp(&a.oom_kills_delta))
                .then_with(|| cmp_cgroup_activity(a, b))
        });
        return samples;
    }

    let mut pressured = Vec::new();
    let mut leaves = Vec::new();
    let mut parents = Vec::new();
    for cg in samples {
        if cgroup_is_pressured(&cg) {
            pressured.push(cg);
        } else if cg.is_leaf {
            leaves.push(cg);
        } else {
            parents.push(cg);
        }
    }
    pressured.sort_by(|a, b| {
        b.oom_kills_delta
            .cmp(&a.oom_kills_delta)
            .then_with(|| cmp_cgroup_activity(a, b))
    });
    leaves.sort_by(cmp_cgroup_activity);
    parents.sort_by(cmp_cgroup_activity);

    let mut out = Vec::with_capacity(limit);
    for cg in pressured {
        if out.len() >= limit {
            break;
        }
        out.push(cg);
    }
    let remaining = limit.saturating_sub(out.len());
    let leaf_cap = remaining.min(MAX_LEAF_SNAPSHOT_CGROUPS);
    let mut leaves_iter = leaves.into_iter();
    for _ in 0..leaf_cap {
        if let Some(cg) = leaves_iter.next() {
            out.push(cg);
        } else {
            break;
        }
    }
    for cg in parents {
        if out.len() >= limit {
            break;
        }
        out.push(cg);
    }
    for cg in leaves_iter {
        if out.len() >= limit {
            break;
        }
        out.push(cg);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn make_temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro_cg_{tag}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("cgroup.controllers"), "cpu memory io\n").expect("controllers");
        dir
    }

    fn write_cg(dir: &Path, usage_usec: u64, mem_cur: u64, oom_kill: u64, rbytes: u64) {
        fs::create_dir_all(dir).expect("mkdir cg");
        fs::write(dir.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).expect("cpu.stat");
        fs::write(dir.join("memory.current"), format!("{mem_cur}\n")).expect("mem.current");
        fs::write(
            dir.join("memory.events"),
            format!("low 0\nhigh 0\nmax 0\noom 0\noom_kill {oom_kill}\n"),
        )
        .expect("mem.events");
        fs::write(
            dir.join("io.stat"),
            format!("8:0 rbytes={rbytes} wbytes=0 rios=1 wios=0\n"),
        )
        .expect("io.stat");
    }

    #[test]
    fn synthetic_tree_tracks_deltas_leaves_oom_and_prunes_departed() {
        let root = make_temp_root("basic");
        let slice = root.join("user.slice");
        let leaf = slice.join("job.scope");
        write_cg(&slice, 1_000_000, 1024, 0, 4096);
        write_cg(&leaf, 500_000, 512, 0, 1024);

        let mut collector = CgroupV2Collector::with_root(root.clone(), 64);
        let mut scratch = ScratchBuffers::new();
        let t0 = Instant::now();
        let s1 = collector.collect(1, 0, None, t0, &mut scratch);
        assert_eq!(s1.len(), 2);
        assert!(
            s1.iter()
                .any(|c| c.path.as_ref() == "/user.slice" && !c.is_leaf)
        );
        assert!(
            s1.iter()
                .any(|c| c.path.as_ref() == "/user.slice/job.scope" && c.is_leaf)
        );
        assert_eq!(collector.cached_fd_count(), 2);

        // Advance CPU, IO, and OOM counters; host_oom_delta forces immediate memory.events read.
        write_cg(&slice, 1_500_000, 2048, 0, 8192);
        write_cg(&leaf, 1_000_000, 1024, 2, 5120);
        let s2 = collector.collect(2, 2, None, t0 + Duration::from_secs(1), &mut scratch);
        let leaf_s2 = s2
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/job.scope")
            .expect("leaf s2");
        assert!(leaf_s2.cpu_pct.value() > 40.0);
        assert_eq!(leaf_s2.oom_kills_delta, 2);
        assert_eq!(leaf_s2.io_read_bytes_per_sec, 4096);

        // Add a brand-new transient scope under an already-listed parent; observed absence captures usage.
        let transient = slice.join("transient.scope");
        write_cg(&transient, 200_000, 256, 0, 2048);
        let s3 = collector.collect(31, 0, None, t0 + Duration::from_secs(2), &mut scratch);
        let tr = s3
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/transient.scope")
            .expect("transient captured on first tick");
        assert!(tr.cpu_pct.value() > 10.0);
        assert_eq!(tr.io_read_bytes_per_sec, 2048);

        // Remove leaf + transient; full rescan prunes state and FDs cleanly.
        fs::remove_dir_all(&leaf).expect("rm leaf");
        fs::remove_dir_all(&transient).expect("rm transient");
        let _ = collector.collect(61, 0, None, t0 + Duration::from_secs(3), &mut scratch);
        assert_eq!(collector.tracked_count(), 1);
        assert_eq!(collector.cached_fd_count(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn child_under_known_leaf_discovered_on_full_rescan_is_baseline_only() {
        let root = make_temp_root("known_leaf");
        let slice = root.join("user.slice");
        let parent_leaf = slice.join("parent.service");
        write_cg(&slice, 1_000_000, 1024, 0, 0);
        write_cg(&parent_leaf, 500_000, 512, 0, 0);

        let mut collector = CgroupV2Collector::with_root(root.clone(), 64);
        let mut scratch = ScratchBuffers::new();
        let t0 = Instant::now();
        let _ = collector.collect(1, 0, None, t0, &mut scratch);
        assert!(collector.known_leaves.contains(&parent_leaf));

        // Add a nested child with huge lifetime usage while parent.service is skipped as a known leaf.
        let nested = parent_leaf.join("sub.scope");
        write_cg(&nested, 30_000_000, 4096, 0, 100_000_000);
        let s31 = collector.collect(31, 0, None, t0 + Duration::from_secs(30), &mut scratch);
        let sub = s31
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/parent.service/sub.scope")
            .expect("nested discovered on full rescan");
        assert_eq!(sub.cpu_pct.value(), 0.0);
        assert_eq!(sub.io_read_bytes_per_sec, 0);

        // Next tick computes the real 1s delta cleanly.
        write_cg(&nested, 30_500_000, 4096, 0, 100_004_096);
        let s32 = collector.collect(32, 0, None, t0 + Duration::from_secs(31), &mut scratch);
        let sub2 = s32
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/parent.service/sub.scope")
            .expect("nested s32");
        assert!((f64::from(sub2.cpu_pct.value()) - 50.0).abs() < 1.0);
        assert_eq!(sub2.io_read_bytes_per_sec, 4096);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_secondary_files_back_off_and_cap_preserves_pressured_and_parents() {
        let root = make_temp_root("cap");
        for i in 0..45_u32 {
            let dir = root.join(format!("slice-{i:02}"));
            let leaf = dir.join("leaf.scope");
            let oom = u64::from(i == 44);
            write_cg(&dir, 10_000 + u64::from(i) * 100, 1024, 0, 0);
            write_cg(&leaf, 5_000 + u64::from(i) * 100, 512, oom, 0);
        }
        // Remove memory.peak on slice-00 to confirm backoff handles absent optional files.
        let _ = fs::remove_file(root.join("slice-00/memory.peak"));

        let mut collector = CgroupV2Collector::with_root(root.clone(), 128);
        let mut scratch = ScratchBuffers::new();
        let t0 = Instant::now();
        let out = collector.collect(1, 0, None, t0, &mut scratch);
        assert_eq!(out.len(), MAX_SNAPSHOT_CGROUPS);
        assert!(out.iter().any(|c| c.is_leaf));
        assert!(out.iter().any(|c| !c.is_leaf));

        // Trigger OOM on slice-44 leaf and verify it ranks first even with low CPU.
        write_cg(&root.join("slice-44/leaf.scope"), 5_000, 512, 3, 0);
        let out2 = collector.collect(2, 1, None, t0 + Duration::from_secs(1), &mut scratch);
        assert_eq!(out2.len(), MAX_SNAPSHOT_CGROUPS);
        assert_eq!(
            out2.first().expect("first").path.as_ref(),
            "/slice-44/leaf.scope"
        );
        assert_eq!(out2.first().expect("first").oom_kills_delta, 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dormant_leaf_wakeup_captures_full_cpu_burst_and_promotes_to_1hz() {
        let root = make_temp_root("dormant");
        let slice = root.join("user.slice");
        let leaf = slice.join("worker.scope");
        write_cg(&slice, 1_000_000, 1024, 0, 0);
        write_cg(&leaf, 1_000_000, 512, 0, 0);

        let mut collector = CgroupV2Collector::with_root(root.clone(), 64);
        let mut scratch = ScratchBuffers::new();
        let t0 = Instant::now();
        let tick_at = |t: u64| t0 + Duration::from_secs(t - 1);
        for tick in 1..=6_u64 {
            let _ = collector.collect(tick, 0, None, tick_at(tick), &mut scratch);
        }

        let slot_hash = collector.states.get(&leaf).expect("leaf state").slot_hash;
        assert!(
            collector.states.get(&leaf).expect("leaf").idle_streak >= DORMANT_IDLE_STREAK_THRESHOLD
        );

        let is_due = |t: u64| {
            t.wrapping_add(slot_hash)
                .is_multiple_of(DORMANT_LEAF_CPU_TICKS)
        };
        let mut skip_tick = 7_u64;
        while is_due(skip_tick) {
            let _ = collector.collect(skip_tick, 0, None, tick_at(skip_tick), &mut scratch);
            skip_tick += 1;
        }
        let burst_usage = 3_000_000_u64;
        write_cg(&leaf, burst_usage, 512, 0, 0);
        let prev_at = collector
            .states
            .get(&leaf)
            .expect("leaf")
            .prev_cpu
            .expect("prev_cpu")
            .1;
        let skipped = collector.collect(skip_tick, 0, None, tick_at(skip_tick), &mut scratch);
        let leaf_skipped = skipped
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/worker.scope")
            .expect("leaf skipped sample");
        assert_eq!(leaf_skipped.cpu_pct.value(), 0.0);

        let mut wake_tick = skip_tick + 1;
        while !is_due(wake_tick) {
            let _ = collector.collect(wake_tick, 0, None, tick_at(wake_tick), &mut scratch);
            wake_tick += 1;
        }
        let wake_at = tick_at(wake_tick);
        let woken = collector.collect(wake_tick, 0, None, wake_at, &mut scratch);
        let leaf_woken = woken
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/worker.scope")
            .expect("leaf woken sample");
        let dt_secs = wake_at.duration_since(prev_at).as_secs_f64();
        let expected_pct = (2_000_000.0 / (dt_secs * 1_000_000.0)) * 100.0;
        assert!(
            (f64::from(leaf_woken.cpu_pct.value()) - expected_pct).abs() < 1.0,
            "got {} expected {expected_pct}",
            leaf_woken.cpu_pct.value()
        );
        assert_eq!(collector.states.get(&leaf).expect("leaf").idle_streak, 0);

        write_cg(&leaf, burst_usage + 500_000, 512, 0, 0);
        let promoted =
            collector.collect(wake_tick + 1, 0, None, tick_at(wake_tick + 1), &mut scratch);
        let leaf_promoted = promoted
            .iter()
            .find(|c| c.path.as_ref() == "/user.slice/worker.scope")
            .expect("leaf promoted sample");
        assert!(
            (f64::from(leaf_promoted.cpu_pct.value()) - 50.0).abs() < 1.0,
            "got {}",
            leaf_promoted.cpu_pct.value()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn secondary_fds_respect_cap_shed_and_prune_departed() {
        let root = make_temp_root("secfds");
        for i in 0..25_u32 {
            write_cg(
                &root.join(format!("slice-{i:02}")),
                10_000 + u64::from(i) * 100,
                1024,
                0,
                0,
            );
        }
        let mut collector = CgroupV2Collector::with_root(root.clone(), 128);
        let mut scratch = ScratchBuffers::new();
        let t0 = Instant::now();
        let _ = collector.collect(1, 0, None, t0, &mut scratch);
        assert_eq!(collector.cached_fd_count(), 25);
        assert_eq!(collector.cached_secondary_fd_count(), HOT_SECONDARY_FD_CAP);

        // Departed pruning before monotonic cap shrink.
        for i in 20..25_u32 {
            fs::remove_dir_all(root.join(format!("slice-{i:02}"))).expect("rm slice");
        }
        let _ = collector.collect(31, 0, None, t0 + Duration::from_secs(1), &mut scratch);
        assert_eq!(collector.tracked_count(), 20);
        assert_eq!(collector.cached_fd_count(), 20);
        assert_eq!(collector.cached_secondary_fd_count(), HOT_SECONDARY_FD_CAP);

        // Outer shed shrinks caps monotonically and must never raise them back up.
        collector.shed_fds(64);
        assert_eq!(collector.cached_fd_count(), 0);
        assert_eq!(collector.cached_secondary_fd_count(), 0);
        assert_eq!(collector.cpu_fd_cap, 64);
        assert_eq!(collector.hot_fd_cap, 0);

        collector.shed_fds(128);
        assert_eq!(collector.cpu_fd_cap, 64);
        assert_eq!(collector.hot_fd_cap, 0);

        let _ = collector.collect(32, 0, None, t0 + Duration::from_secs(2), &mut scratch);
        assert_eq!(collector.cached_fd_count(), 20);
        assert_eq!(collector.cached_secondary_fd_count(), 0);

        // Internal shed halves at most once per tick.
        collector.shed_fds_internal(33);
        assert_eq!(collector.cpu_fd_cap, 32);
        collector.shed_fds_internal(33);
        assert_eq!(collector.cpu_fd_cap, 32);
        collector.shed_fds_internal(34);
        assert_eq!(collector.cpu_fd_cap, 16);

        let _ = fs::remove_dir_all(&root);
    }
}
