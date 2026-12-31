use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::Arc;

use crate::lens::{SubsystemStates, evaluate_subsystems};
use crate::types::{
    Bytes, CpuMetrics, FrameMetrics, GpuMetrics, HealthState, HostId, HostInfo, MemoryMetrics,
    NetworkMetrics, NonNegF32, Pid, ProcessSample, StorageMetrics, SystemSnapshot,
};

/// Number of newest frames kept with full uncompacted process lists for fine-grained scrubbing.
pub const AGED_FULL_RECENT_FRAMES: usize = 30;
/// Target maximum number of processes retained per aged historical frame (plus ancestor PIDs).
pub const AGED_COMPACT_MAX_PROCESSES: usize = 32;

const INITIAL_RING_RESERVE: usize = 64;
const FULL_ROW_POOL_CAP: usize = AGED_FULL_RECENT_FRAMES + 2;
const SPARSE_MIN_SLACK: usize = 256;
const NONE_STR_ID: u32 = u32::MAX;
const TWO_GIB_BYTES: u64 = 2 * 1_073_741_824;
const FOUR_GIB_BYTES: u64 = 4 * 1_073_741_824;

/// Fixed 32-byte numeric representation of one process sample inside [`HistoryStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct CompactProcessRow {
    pub rss_bytes: u64,
    pub vram_bytes: u64,
    pub io_bytes_per_sec: u64,
    pub meta_id: u32,
    pub cpu_pct_bits: u32,
}

const _: () = assert!(std::mem::size_of::<CompactProcessRow>() == 32);

#[derive(Debug, Clone)]
struct StringSlot {
    value: Arc<str>,
    refs: u32,
}

#[derive(Debug, Clone, Default)]
struct StringInterner {
    slots: Vec<Option<StringSlot>>,
    by_str: HashMap<Arc<str>, u32>,
    free_list: Vec<u32>,
    live_count: usize,
}

impl StringInterner {
    fn lookup(&self, value: &str) -> Option<u32> {
        self.by_str.get(value).copied()
    }

    fn intern(&mut self, value: &Arc<str>) -> (u32, Arc<str>) {
        if let Some(&id) = self.by_str.get(value.as_ref())
            && let Some(Some(slot)) = self.slots.get_mut(id as usize)
        {
            slot.refs = slot.refs.saturating_add(1);
            return (id, Arc::clone(&slot.value));
        }
        let canonical = Arc::clone(value);
        let id = if let Some(reused) = self.free_list.pop() {
            if let Some(slot_opt) = self.slots.get_mut(reused as usize) {
                *slot_opt = Some(StringSlot {
                    value: Arc::clone(&canonical),
                    refs: 1,
                });
            }
            reused
        } else {
            let next_idx = u32::try_from(self.slots.len()).unwrap_or(u32::MAX - 1);
            self.slots.push(Some(StringSlot {
                value: Arc::clone(&canonical),
                refs: 1,
            }));
            next_idx
        };
        let _ = self.by_str.insert(Arc::clone(&canonical), id);
        self.live_count = self.live_count.saturating_add(1);
        (id, canonical)
    }

    fn get(&self, id: u32) -> Option<&Arc<str>> {
        if id == NONE_STR_ID {
            return None;
        }
        self.slots.get(id as usize)?.as_ref().map(|s| &s.value)
    }

    fn release(&mut self, id: u32) {
        if id == NONE_STR_ID {
            return;
        }
        let Some(slot_opt) = self.slots.get_mut(id as usize) else {
            return;
        };
        let Some(slot) = slot_opt.as_mut() else {
            return;
        };
        if slot.refs > 1 {
            slot.refs -= 1;
            return;
        }
        if let Some(removed) = slot_opt.take() {
            let _ = self.by_str.remove(&removed.value);
            self.free_list.push(id);
            self.live_count = self.live_count.saturating_sub(1);
            self.maybe_shrink();
        }
    }

    fn maybe_shrink(&mut self) {
        let threshold = self
            .live_count
            .saturating_mul(4)
            .saturating_add(SPARSE_MIN_SLACK);
        if self.by_str.capacity() > threshold {
            self.by_str.shrink_to_fit();
        }
        if self.slots.len() > threshold {
            while matches!(self.slots.last(), Some(None)) {
                let _ = self.slots.pop();
            }
            let valid_len = u32::try_from(self.slots.len()).unwrap_or(u32::MAX - 1);
            self.free_list.retain(|&id| id < valid_len);
            self.slots.shrink_to_fit();
            self.free_list.shrink_to_fit();
        }
    }

    const fn live_count(&self) -> usize {
        self.live_count
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ProcessMetaKey {
    pid: Pid,
    ppid: u32,
    name_id: u32,
    cmdline_id: u32,
    cwd_id: u32,
    session_tag_id: u32,
}

#[derive(Debug, Clone, Copy)]
struct ProcessMetaSlot {
    meta: ProcessMetaKey,
    refs: u32,
}

#[derive(Debug, Clone, Default)]
struct ProcessMetaInterner {
    strings: StringInterner,
    slots: Vec<Option<ProcessMetaSlot>>,
    by_key: HashMap<ProcessMetaKey, u32>,
    free_list: Vec<u32>,
    live_count: usize,
}

impl ProcessMetaInterner {
    fn lookup_existing_key(&self, sample: &ProcessSample) -> Option<ProcessMetaKey> {
        let name_id = self.strings.lookup(&sample.name)?;
        let cmdline_id = self.strings.lookup(&sample.cmdline)?;
        let cwd_id = match sample.cwd.as_deref() {
            Some(s) => self.strings.lookup(s)?,
            None => NONE_STR_ID,
        };
        let session_tag_id = match sample.session_tag.as_deref() {
            Some(s) => self.strings.lookup(s)?,
            None => NONE_STR_ID,
        };
        Some(ProcessMetaKey {
            pid: sample.pid,
            ppid: sample.ppid,
            name_id,
            cmdline_id,
            cwd_id,
            session_tag_id,
        })
    }

    fn apply_canonical_strings(&self, key: ProcessMetaKey, sample: &mut ProcessSample) {
        if let Some(name) = self.strings.get(key.name_id) {
            sample.name = Arc::clone(name);
        }
        if let Some(cmdline) = self.strings.get(key.cmdline_id) {
            sample.cmdline = Arc::clone(cmdline);
        }
        sample.cwd = self.strings.get(key.cwd_id).map(Arc::clone);
        sample.session_tag = self.strings.get(key.session_tag_id).map(Arc::clone);
    }

    fn intern(&mut self, sample: &mut ProcessSample) -> u32 {
        // Read-only lookup first so cache hits never bump underlying string refcounts.
        if let Some(key) = self.lookup_existing_key(sample)
            && let Some(&id) = self.by_key.get(&key)
            && let Some(Some(slot)) = self.slots.get_mut(id as usize)
        {
            slot.refs = slot.refs.saturating_add(1);
            self.apply_canonical_strings(key, sample);
            return id;
        }
        let (name_id, name) = self.strings.intern(&sample.name);
        let (cmdline_id, cmdline) = self.strings.intern(&sample.cmdline);
        let (cwd_id, cwd) = match sample.cwd.as_ref() {
            Some(s) => {
                let (id, arc) = self.strings.intern(s);
                (id, Some(arc))
            }
            None => (NONE_STR_ID, None),
        };
        let (session_tag_id, session_tag) = match sample.session_tag.as_ref() {
            Some(s) => {
                let (id, arc) = self.strings.intern(s);
                (id, Some(arc))
            }
            None => (NONE_STR_ID, None),
        };
        sample.name = name;
        sample.cmdline = cmdline;
        sample.cwd = cwd;
        sample.session_tag = session_tag;
        let key = ProcessMetaKey {
            pid: sample.pid,
            ppid: sample.ppid,
            name_id,
            cmdline_id,
            cwd_id,
            session_tag_id,
        };
        let id = if let Some(reused) = self.free_list.pop() {
            if let Some(slot_opt) = self.slots.get_mut(reused as usize) {
                *slot_opt = Some(ProcessMetaSlot { meta: key, refs: 1 });
            }
            reused
        } else {
            let next_idx = u32::try_from(self.slots.len()).unwrap_or(u32::MAX - 1);
            self.slots
                .push(Some(ProcessMetaSlot { meta: key, refs: 1 }));
            next_idx
        };
        let _ = self.by_key.insert(key, id);
        self.live_count = self.live_count.saturating_add(1);
        id
    }

    fn get(&self, id: u32) -> Option<ProcessMetaKey> {
        self.slots.get(id as usize)?.as_ref().map(|s| s.meta)
    }

    fn release(&mut self, id: u32) {
        let Some(slot_opt) = self.slots.get_mut(id as usize) else {
            return;
        };
        let Some(slot) = slot_opt.as_mut() else {
            return;
        };
        if slot.refs > 1 {
            slot.refs -= 1;
            return;
        }
        if let Some(removed) = slot_opt.take() {
            let _ = self.by_key.remove(&removed.meta);
            self.strings.release(removed.meta.name_id);
            self.strings.release(removed.meta.cmdline_id);
            self.strings.release(removed.meta.cwd_id);
            self.strings.release(removed.meta.session_tag_id);
            self.free_list.push(id);
            self.live_count = self.live_count.saturating_sub(1);
            self.maybe_shrink();
        }
    }

    fn maybe_shrink(&mut self) {
        let threshold = self
            .live_count
            .saturating_mul(4)
            .saturating_add(SPARSE_MIN_SLACK);
        if self.by_key.capacity() > threshold {
            self.by_key.shrink_to_fit();
        }
        if self.slots.len() > threshold {
            while matches!(self.slots.last(), Some(None)) {
                let _ = self.slots.pop();
            }
            let valid_len = u32::try_from(self.slots.len()).unwrap_or(u32::MAX - 1);
            self.free_list.retain(|&id| id < valid_len);
            self.slots.shrink_to_fit();
            self.free_list.shrink_to_fit();
        }
    }

    fn release_rows(&mut self, rows: &[CompactProcessRow]) {
        for row in rows {
            self.release(row.meta_id);
        }
    }

    const fn live_count(&self) -> usize {
        self.live_count
    }

    const fn live_string_count(&self) -> usize {
        self.strings.live_count()
    }
}

#[derive(Debug, Default)]
struct CompactScratch {
    by_pid: HashMap<u32, usize>,
    by_cpu: Vec<usize>,
    scratch: Vec<usize>,
    keep: Vec<bool>,
    seeds: Vec<usize>,
    sessions: HashSet<u32>,
}

impl Clone for CompactScratch {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HostMetaKey {
    id: HostId,
    os_name: String,
    hardware_summary: String,
    logical_cores: u32,
}

#[derive(Debug, Clone)]
struct HostMetaSlot {
    meta: HostMetaKey,
    refs: usize,
}

#[derive(Debug, Clone, Default)]
struct HostMetaInterner {
    slots: Vec<Option<HostMetaSlot>>,
    by_key: HashMap<HostMetaKey, u32>,
    free_list: Vec<u32>,
    live_count: usize,
}

impl HostMetaInterner {
    fn intern(&mut self, host: &HostInfo) -> u32 {
        let key = HostMetaKey {
            id: host.id.clone(),
            os_name: host.os_name.clone(),
            hardware_summary: host.hardware_summary.clone(),
            logical_cores: host.logical_cores,
        };
        if let Some(&id) = self.by_key.get(&key)
            && let Some(Some(slot)) = self.slots.get_mut(id as usize)
        {
            slot.refs = slot.refs.saturating_add(1);
            return id;
        }
        let id = if let Some(reused) = self.free_list.pop() {
            if let Some(slot_opt) = self.slots.get_mut(reused as usize) {
                *slot_opt = Some(HostMetaSlot {
                    meta: key.clone(),
                    refs: 1,
                });
            }
            reused
        } else {
            let next_idx = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
            self.slots.push(Some(HostMetaSlot {
                meta: key.clone(),
                refs: 1,
            }));
            next_idx
        };
        let _ = self.by_key.insert(key, id);
        self.live_count = self.live_count.saturating_add(1);
        id
    }

    fn get(&self, id: u32) -> Option<&HostMetaKey> {
        self.slots.get(id as usize)?.as_ref().map(|s| &s.meta)
    }

    fn release(&mut self, id: u32) {
        let Some(slot_opt) = self.slots.get_mut(id as usize) else {
            return;
        };
        let Some(slot) = slot_opt.as_mut() else {
            return;
        };
        if slot.refs > 1 {
            slot.refs -= 1;
            return;
        }
        if let Some(removed) = slot_opt.take() {
            let _ = self.by_key.remove(&removed.meta);
            self.free_list.push(id);
            self.live_count = self.live_count.saturating_sub(1);
        }
    }

    const fn live_count(&self) -> usize {
        self.live_count
    }
}

#[derive(Debug, Clone)]
struct CompactFrame {
    timestamp_ms: u64,
    host_meta_id: u32,
    uptime_secs: u64,
    cpu: CpuMetrics,
    memory: MemoryMetrics,
    gpus: Vec<GpuMetrics>,
    storage: StorageMetrics,
    network: NetworkMetrics,
    frame: Option<FrameMetrics>,
    rows: Vec<CompactProcessRow>,
    collector_duration_us: u64,
    compacted_omitted_procs: u32,
    default_subsystems: SubsystemStates,
    pressure_score: f32,
}

/// Zero-allocation borrowed view of one frame retained in [`HistoryStore`].
#[derive(Debug, Clone, Copy)]
pub struct HistoryFrameRef<'a> {
    frame: &'a CompactFrame,
    host: &'a HostMetaKey,
    proc_meta: &'a ProcessMetaInterner,
}

impl<'a> HistoryFrameRef<'a> {
    #[must_use]
    pub const fn timestamp_ms(self) -> u64 {
        self.frame.timestamp_ms
    }

    #[must_use]
    pub const fn host_id(self) -> &'a HostId {
        &self.host.id
    }

    #[must_use]
    pub fn host_os_name(self) -> &'a str {
        &self.host.os_name
    }

    #[must_use]
    pub fn host_hardware_summary(self) -> &'a str {
        &self.host.hardware_summary
    }

    #[must_use]
    pub const fn host_logical_cores(self) -> u32 {
        self.host.logical_cores
    }

    #[must_use]
    pub const fn uptime_secs(self) -> u64 {
        self.frame.uptime_secs
    }

    #[must_use]
    pub const fn cpu(self) -> &'a CpuMetrics {
        &self.frame.cpu
    }

    #[must_use]
    pub const fn memory(self) -> &'a MemoryMetrics {
        &self.frame.memory
    }

    #[must_use]
    pub fn gpus(self) -> &'a [GpuMetrics] {
        &self.frame.gpus
    }

    #[must_use]
    pub const fn storage(self) -> &'a StorageMetrics {
        &self.frame.storage
    }

    #[must_use]
    pub const fn network(self) -> &'a NetworkMetrics {
        &self.frame.network
    }

    #[must_use]
    pub const fn frame(self) -> Option<&'a FrameMetrics> {
        self.frame.frame.as_ref()
    }

    #[must_use]
    pub const fn collector_duration_us(self) -> u64 {
        self.frame.collector_duration_us
    }

    #[must_use]
    pub const fn compacted_omitted_procs(self) -> u32 {
        self.frame.compacted_omitted_procs
    }

    #[must_use]
    pub const fn process_count(self) -> usize {
        self.frame.rows.len()
    }

    #[must_use]
    pub const fn is_partial_processes(self) -> bool {
        self.frame.compacted_omitted_procs > 0 || self.frame.rows.is_empty()
    }

    #[must_use]
    pub const fn default_subsystems(self) -> SubsystemStates {
        self.frame.default_subsystems
    }

    #[must_use]
    pub fn default_health(self) -> HealthState {
        self.frame.default_subsystems.worst()
    }

    #[must_use]
    pub const fn pressure_score(self) -> f32 {
        self.frame.pressure_score
    }

    #[must_use]
    pub fn rows(self) -> &'a [CompactProcessRow] {
        &self.frame.rows
    }

    /// Materializes a full [`SystemSnapshot`] sharing interned process metadata `Arc<str>` handles.
    #[must_use]
    pub fn to_snapshot(self) -> SystemSnapshot {
        let mut processes = Vec::with_capacity(self.frame.rows.len());
        for row in &self.frame.rows {
            let Some(meta) = self.proc_meta.get(row.meta_id) else {
                continue;
            };
            let Some(name) = self.proc_meta.strings.get(meta.name_id) else {
                continue;
            };
            let Some(cmdline) = self.proc_meta.strings.get(meta.cmdline_id) else {
                continue;
            };
            processes.push(ProcessSample {
                pid: meta.pid,
                ppid: meta.ppid,
                name: Arc::clone(name),
                cmdline: Arc::clone(cmdline),
                cwd: self.proc_meta.strings.get(meta.cwd_id).map(Arc::clone),
                session_tag: self
                    .proc_meta
                    .strings
                    .get(meta.session_tag_id)
                    .map(Arc::clone),
                cpu_pct: NonNegF32::new(f32::from_bits(row.cpu_pct_bits)),
                rss: Bytes(row.rss_bytes),
                vram: Bytes(row.vram_bytes),
                io_bytes_per_sec: row.io_bytes_per_sec,
            });
        }
        SystemSnapshot {
            timestamp_ms: self.frame.timestamp_ms,
            host: HostInfo {
                id: self.host.id.clone(),
                os_name: self.host.os_name.clone(),
                hardware_summary: self.host.hardware_summary.clone(),
                logical_cores: self.host.logical_cores,
                uptime_secs: self.frame.uptime_secs,
            },
            cpu: self.frame.cpu.clone(),
            memory: self.frame.memory.clone(),
            gpus: self.frame.gpus.clone(),
            storage: self.frame.storage.clone(),
            network: self.frame.network.clone(),
            frame: self.frame.frame.clone(),
            processes,
            collector_duration_us: self.frame.collector_duration_us,
            compacted_omitted_procs: self.frame.compacted_omitted_procs,
        }
    }
}

/// Fixed-capacity ring buffer storing compact process rows and interned metadata for time-travel scrubbing.
#[derive(Debug, Clone)]
pub struct HistoryStore {
    frames: VecDeque<CompactFrame>,
    proc_meta: ProcessMetaInterner,
    host_meta: HostMetaInterner,
    full_row_pool: Vec<Vec<CompactProcessRow>>,
    compact_scratch: CompactScratch,
    latest_snapshot: Option<Arc<SystemSnapshot>>,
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
            proc_meta: ProcessMetaInterner::default(),
            host_meta: HostMetaInterner::default(),
            full_row_pool: Vec::new(),
            compact_scratch: CompactScratch::default(),
            latest_snapshot: None,
            capacity,
            compacted_through_ts: None,
            deferred_pinned_ts: None,
            last_evicted_ts: None,
        }
    }

    /// Creates a zero-allocation ring buffer (used for inactive peer slots until frames arrive).
    #[must_use]
    pub fn new_empty_lazy(capacity: NonZeroUsize) -> Self {
        Self {
            frames: VecDeque::new(),
            proc_meta: ProcessMetaInterner::default(),
            host_meta: HostMetaInterner::default(),
            full_row_pool: Vec::new(),
            compact_scratch: CompactScratch::default(),
            latest_snapshot: None,
            capacity,
            compacted_through_ts: None,
            deferred_pinned_ts: None,
            last_evicted_ts: None,
        }
    }

    /// Wraps an already-chronological list of shared snapshots into a compact store.
    #[must_use]
    pub fn from_shared_frames(frames: Vec<Arc<SystemSnapshot>>, capacity: NonZeroUsize) -> Self {
        let effective_capacity =
            NonZeroUsize::new(frames.len()).map_or(capacity, |n| n.max(capacity));
        let mut store = Self::new(effective_capacity);
        for frame in frames {
            store.push(Arc::unwrap_or_clone(frame));
        }
        store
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

    /// Returns chronological materialized snapshots strictly newer than `since_ts_ms`, or all retained samples for `None`.
    #[must_use]
    pub fn backfill_since(&self, since_ts_ms: Option<u64>) -> Vec<Arc<SystemSnapshot>> {
        let start = since_ts_ms.map_or(0, |ts| {
            self.frames
                .partition_point(|frame| frame.timestamp_ms <= ts)
        });
        self.materialize_range(start, self.frames.len())
    }

    /// Returns chronological materialized snapshots inside the inclusive `[from_ms, to_ms]` window.
    #[must_use]
    pub fn backfill_window(
        &self,
        from_ms: Option<u64>,
        to_ms: Option<u64>,
    ) -> Vec<Arc<SystemSnapshot>> {
        let (start, end) = self.window_bounds(from_ms, to_ms);
        self.materialize_range(start, end)
    }

    fn materialize_range(&self, start: usize, end: usize) -> Vec<Arc<SystemSnapshot>> {
        let last_idx = self.frames.len().checked_sub(1);
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        for idx in start..end {
            if last_idx == Some(idx)
                && let Some(latest) = self.latest_snapshot.as_ref()
            {
                out.push(Arc::clone(latest));
            } else if let Some(frame_ref) = self.frame(idx) {
                out.push(Arc::new(frame_ref.to_snapshot()));
            }
        }
        out
    }

    /// Iterates zero-allocation frame views inside the inclusive `[from_ms, to_ms]` window.
    pub fn iter_window_frames(
        &self,
        from_ms: Option<u64>,
        to_ms: Option<u64>,
    ) -> impl Iterator<Item = HistoryFrameRef<'_>> {
        let (start, end) = self.window_bounds(from_ms, to_ms);
        self.frames
            .range(start..end)
            .filter_map(|frame| self.make_frame_ref(frame))
    }

    /// Iterates chronological snapshots inside the inclusive `[from_ms, to_ms]` window.
    pub fn iter_window(
        &self,
        from_ms: Option<u64>,
        to_ms: Option<u64>,
    ) -> impl Iterator<Item = Cow<'_, SystemSnapshot>> {
        let (start, end) = self.window_bounds(from_ms, to_ms);
        let last_idx = self.frames.len().checked_sub(1);
        (start..end).filter_map(move |idx| self.get_with_last(idx, last_idx))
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

    fn take_row_buffer(&mut self, needed: usize) -> Vec<CompactProcessRow> {
        if let Some(mut buf) = self.full_row_pool.pop() {
            buf.clear();
            if buf.capacity() < needed {
                buf.reserve(needed - buf.capacity());
            }
            buf
        } else {
            Vec::with_capacity(needed)
        }
    }

    fn recycle_row_buffer(&mut self, mut rows: Vec<CompactProcessRow>) {
        // Keep only full-sized buffers so evicted aged frames (~32 rows) never displace full pools.
        let min_pool_cap = AGED_COMPACT_MAX_PROCESSES.saturating_mul(2);
        if self.full_row_pool.len() < FULL_ROW_POOL_CAP && rows.capacity() >= min_pool_cap {
            rows.clear();
            self.full_row_pool.push(rows);
        }
    }

    fn build_compact_frame(&mut self, snapshot: &mut SystemSnapshot) -> CompactFrame {
        let host_meta_id = self.host_meta.intern(&snapshot.host);
        let mut rows = self.take_row_buffer(snapshot.processes.len());
        for proc_sample in &mut snapshot.processes {
            let meta_id = self.proc_meta.intern(proc_sample);
            rows.push(CompactProcessRow {
                rss_bytes: proc_sample.rss.as_u64(),
                vram_bytes: proc_sample.vram.as_u64(),
                io_bytes_per_sec: proc_sample.io_bytes_per_sec,
                meta_id,
                cpu_pct_bits: proc_sample.cpu_pct.value().to_bits(),
            });
        }
        let default_subsystems = evaluate_subsystems(snapshot);
        let pressure_score = snapshot_pressure_score(snapshot);
        CompactFrame {
            timestamp_ms: snapshot.timestamp_ms,
            host_meta_id,
            uptime_secs: snapshot.host.uptime_secs,
            cpu: snapshot.cpu.clone(),
            memory: snapshot.memory.clone(),
            gpus: snapshot.gpus.clone(),
            storage: snapshot.storage.clone(),
            network: snapshot.network.clone(),
            frame: snapshot.frame.clone(),
            rows,
            collector_duration_us: snapshot.collector_duration_us,
            compacted_omitted_procs: snapshot.compacted_omitted_procs,
            default_subsystems,
            pressure_score,
        }
    }

    fn release_frame(&mut self, frame: CompactFrame) {
        self.proc_meta.release_rows(&frame.rows);
        self.host_meta.release(frame.host_meta_id);
        self.recycle_row_buffer(frame.rows);
    }

    /// Pushes a snapshot, enforcing monotonic timestamps and bounded ring capacity.
    pub fn push(&mut self, mut snapshot: SystemSnapshot) {
        let back_is_max = self.frames.back().is_some_and(|prev| {
            snapshot.timestamp_ms <= prev.timestamp_ms && prev.timestamp_ms == u64::MAX
        });

        if back_is_max {
            snapshot.timestamp_ms = u64::MAX;
            let new_frame = self.build_compact_frame(&mut snapshot);
            if let Some(prev) = self.frames.back_mut() {
                let evicted = std::mem::replace(prev, new_frame);
                self.release_frame(evicted);
            }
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
            if let Some(prev) = self.frames.back()
                && snapshot.timestamp_ms <= prev.timestamp_ms
            {
                snapshot.timestamp_ms = prev.timestamp_ms.saturating_add(1);
            }
            // Intern before releasing evicted entries so persistent processes stay in place
            // without refcount drop-to-zero churn across steady-state ticks.
            let new_frame = self.build_compact_frame(&mut snapshot);
            if self.frames.len() == self.capacity.get()
                && let Some(evicted) = self.frames.pop_front()
            {
                self.last_evicted_ts = Some(evicted.timestamp_ms);
                self.release_frame(evicted);
            }
            self.frames.push_back(new_frame);
        }

        self.latest_snapshot = Some(Arc::new(snapshot));

        debug_assert!(self.frames.len() <= self.capacity.get());
        debug_assert!(
            self.frames
                .iter()
                .zip(self.frames.iter().skip(1))
                .all(|(a, b)| a.timestamp_ms < b.timestamp_ms)
        );
    }

    fn compact_frame_at(&mut self, idx: usize, max_aged_procs: usize) -> bool {
        let Some(frame) = self.frames.get_mut(idx) else {
            return false;
        };
        let orig_len = frame.rows.len();
        if orig_len <= max_aged_procs {
            return false;
        }
        let dropped = select_kept_indices_compact(
            &frame.rows,
            &self.proc_meta,
            max_aged_procs,
            &mut self.compact_scratch,
        );
        if dropped == 0 {
            return false;
        }
        let retained = orig_len.saturating_sub(dropped);
        let mut old_rows = std::mem::replace(&mut frame.rows, Vec::with_capacity(retained));
        for (row, &selected) in old_rows.drain(..).zip(self.compact_scratch.keep.iter()) {
            if selected {
                frame.rows.push(row);
            } else {
                self.proc_meta.release(row.meta_id);
            }
        }
        frame.compacted_omitted_procs = frame
            .compacted_omitted_procs
            .saturating_add(u32::try_from(dropped).unwrap_or(u32::MAX));
        let _ = frame;
        self.recycle_row_buffer(old_rows);
        true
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
        let last_idx = self.frames.len().checked_sub(1);
        let mut touched_latest = false;

        if let Some(prev_deferred) = self.deferred_pinned_ts
            && Some(prev_deferred) != pinned_ts
        {
            let pos = self
                .frames
                .partition_point(|frame| frame.timestamp_ms < prev_deferred);
            if pos < cutoff
                && self
                    .frames
                    .get(pos)
                    .is_some_and(|frame| frame.timestamp_ms == prev_deferred)
                && self.compact_frame_at(pos, max_aged_procs)
                && last_idx == Some(pos)
            {
                touched_latest = true;
            }
            self.deferred_pinned_ts = None;
        }
        let start = self.compacted_through_ts.map_or(0, |ts| {
            self.frames
                .partition_point(|frame| frame.timestamp_ms <= ts)
        });
        for idx in start..cutoff {
            let is_pinned = self
                .frames
                .get(idx)
                .is_some_and(|frame| Some(frame.timestamp_ms) == pinned_ts);
            if is_pinned {
                self.deferred_pinned_ts = pinned_ts;
            } else if self.compact_frame_at(idx, max_aged_procs) && last_idx == Some(idx) {
                touched_latest = true;
            }
        }
        if let Some(last_compacted) = self.frames.get(cutoff.saturating_sub(1)) {
            self.compacted_through_ts = Some(last_compacted.timestamp_ms);
        }
        if touched_latest {
            self.latest_snapshot = self
                .frames
                .back()
                .and_then(|frame| self.make_frame_ref(frame))
                .map(|r| Arc::new(r.to_snapshot()));
        }
    }

    fn make_frame_ref<'a>(&'a self, frame: &'a CompactFrame) -> Option<HistoryFrameRef<'a>> {
        let host = self.host_meta.get(frame.host_meta_id)?;
        Some(HistoryFrameRef {
            frame,
            host,
            proc_meta: &self.proc_meta,
        })
    }

    /// Zero-allocation view of frame `index`.
    #[must_use]
    pub fn frame(&self, index: usize) -> Option<HistoryFrameRef<'_>> {
        self.frames
            .get(index)
            .and_then(|frame| self.make_frame_ref(frame))
    }

    /// Iterates zero-allocation views from oldest to newest.
    pub fn frames(&self) -> impl Iterator<Item = HistoryFrameRef<'_>> {
        self.frames
            .iter()
            .filter_map(|frame| self.make_frame_ref(frame))
    }

    /// Number of live deduplicated process metadata entries held across retained frames.
    #[must_use]
    pub const fn interned_process_meta_count(&self) -> usize {
        self.proc_meta.live_count()
    }

    /// Number of live deduplicated process strings shared across all retained PIDs.
    #[must_use]
    pub const fn interned_string_count(&self) -> usize {
        self.proc_meta.live_string_count()
    }

    /// Number of live deduplicated host metadata entries held across retained frames.
    #[must_use]
    pub const fn interned_host_meta_count(&self) -> usize {
        self.host_meta.live_count()
    }

    /// Oldest retained snapshot timestamp without materializing process rows.
    #[must_use]
    pub fn oldest_timestamp_ms(&self) -> Option<u64> {
        self.frames.front().map(|f| f.timestamp_ms)
    }

    /// Latest retained snapshot timestamp without materializing process rows.
    #[must_use]
    pub fn latest_timestamp_ms(&self) -> Option<u64> {
        self.frames.back().map(|f| f.timestamp_ms)
    }

    /// Oldest retained snapshot.
    #[must_use]
    pub fn oldest(&self) -> Option<Cow<'_, SystemSnapshot>> {
        self.get(0)
    }

    /// Timestamp of the most recently evicted frame when the ring reached capacity, if any.
    #[must_use]
    pub const fn last_evicted_ts(&self) -> Option<u64> {
        self.last_evicted_ts
    }

    /// Most recent snapshot (borrowed directly from the cached latest snapshot).
    #[must_use]
    pub fn latest(&self) -> Option<&SystemSnapshot> {
        self.latest_snapshot.as_deref()
    }

    /// Snapshot at index `0..len()` (`Cow::Borrowed` for the latest frame, `Cow::Owned` otherwise).
    #[must_use]
    pub fn get(&self, index: usize) -> Option<Cow<'_, SystemSnapshot>> {
        self.get_with_last(index, self.frames.len().checked_sub(1))
    }

    fn get_with_last(
        &self,
        index: usize,
        last_idx: Option<usize>,
    ) -> Option<Cow<'_, SystemSnapshot>> {
        if last_idx == Some(index)
            && let Some(latest) = self.latest_snapshot.as_deref()
        {
            return Some(Cow::Borrowed(latest));
        }
        self.frame(index).map(|f| Cow::Owned(f.to_snapshot()))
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
        (self.frames.get(idx)?.timestamp_ms == timestamp_ms).then_some(idx)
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
    pub fn iter(&self) -> impl Iterator<Item = Cow<'_, SystemSnapshot>> {
        let last_idx = self.frames.len().checked_sub(1);
        (0..self.frames.len()).filter_map(move |idx| self.get_with_last(idx, last_idx))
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
            .max_by(|(_, a), (_, b)| a.pressure_score.total_cmp(&b.pressure_score))
            .map(|(idx, _)| idx)
    }

    /// Selects the most severe retained observation, favoring real constraints over notices.
    #[must_use]
    pub fn find_peak_spike_index(&self) -> Option<usize> {
        self.find_peak_spike_index_by_frame(|frame| frame.default_subsystems().worst())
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

    /// Zero-allocation peak spike lookup using a frame-view health evaluator.
    #[must_use]
    pub fn find_peak_spike_index_by_frame(
        &self,
        health: impl Fn(HistoryFrameRef<'_>) -> HealthState,
    ) -> Option<usize> {
        self.frames
            .iter()
            .enumerate()
            .filter_map(|(idx, frame)| {
                let view = self.make_frame_ref(frame)?;
                let severity = health(view);
                (severity != HealthState::Healthy).then(|| {
                    let score = if severity == HealthState::Notice {
                        frame.network.peak_counter_rate() as f32
                    } else {
                        frame.pressure_score
                    };
                    (idx, severity, score)
                })
            })
            .max_by(|(_, a, a_score), (_, b, b_score)| {
                a.cmp(b).then_with(|| a_score.total_cmp(b_score))
            })
            .map(|(idx, _, _)| idx)
    }

    /// Uses the supplied lens's warning rules to rank the retained samples.
    #[must_use]
    pub fn find_peak_spike_index_by(
        &self,
        health: impl Fn(&SystemSnapshot) -> HealthState,
    ) -> Option<usize> {
        self.iter()
            .enumerate()
            .filter_map(|(idx, frame)| {
                let severity = health(&frame);
                (severity != HealthState::Healthy).then(|| {
                    let score = if severity == HealthState::Notice {
                        frame.network.peak_counter_rate() as f32
                    } else {
                        snapshot_pressure_score(&frame)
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

struct CompactProcKey<'a> {
    pid: Pid,
    ppid: u32,
    session_tag: Option<&'a str>,
    cpu_pct: NonNegF32,
    rss: Bytes,
    vram: Bytes,
    io_bytes_per_sec: u64,
}

fn mark_critical_compact_rows(
    rows: &[CompactProcessRow],
    proc_meta: &ProcessMetaInterner,
    sc: &mut CompactScratch,
) -> usize {
    let mut kept_count = 0_usize;
    let mut has_4g_vram = false;
    let mut has_2g_vram = false;
    for &idx in &sc.by_cpu {
        let Some(row) = rows.get(idx) else {
            continue;
        };
        let Some(meta) = proc_meta.get(row.meta_id) else {
            continue;
        };
        let mut need = false;
        if !has_4g_vram && row.vram_bytes >= FOUR_GIB_BYTES {
            has_4g_vram = true;
            has_2g_vram = true;
            need = true;
        } else if !has_2g_vram && row.vram_bytes >= TWO_GIB_BYTES {
            has_2g_vram = true;
            need = true;
        }
        if sc.sessions.len() < 2
            && meta.session_tag_id != NONE_STR_ID
            && sc.sessions.insert(meta.session_tag_id)
        {
            need = true;
        }
        if need
            && let Some(slot) = sc.keep.get_mut(idx)
            && !*slot
        {
            *slot = true;
            kept_count = kept_count.saturating_add(1);
        }
        if has_4g_vram && has_2g_vram && sc.sessions.len() >= 2 {
            break;
        }
    }
    kept_count
}

fn retain_compact_ancestors(
    rows: &[CompactProcessRow],
    proc_meta: &ProcessMetaInterner,
    sc: &mut CompactScratch,
) {
    for (idx, &flag) in sc.keep.iter().enumerate() {
        if flag {
            sc.seeds.push(idx);
        }
    }
    for &start_idx in &sc.seeds {
        let mut cur_idx = start_idx;
        let mut hops = 0_usize;
        while hops < 32 {
            let Some(cur) = rows.get(cur_idx).and_then(|r| proc_meta.get(r.meta_id)) else {
                break;
            };
            if cur.ppid <= 1 || cur.ppid == cur.pid.get() {
                break;
            }
            let Some(&parent_idx) = sc.by_pid.get(&cur.ppid) else {
                break;
            };
            if let Some(slot) = sc.keep.get_mut(parent_idx) {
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

fn cmp_compact_row_cpu(
    a: &CompactProcessRow,
    ma: ProcessMetaKey,
    b: &CompactProcessRow,
    mb: ProcessMetaKey,
) -> std::cmp::Ordering {
    NonNegF32::new(f32::from_bits(b.cpu_pct_bits))
        .cmp(&NonNegF32::new(f32::from_bits(a.cpu_pct_bits)))
        .then_with(|| b.rss_bytes.cmp(&a.rss_bytes))
        .then_with(|| b.io_bytes_per_sec.cmp(&a.io_bytes_per_sec))
        .then_with(|| b.vram_bytes.cmp(&a.vram_bytes))
        .then_with(|| ma.pid.cmp(&mb.pid))
}

fn select_kept_indices_compact(
    rows: &[CompactProcessRow],
    proc_meta: &ProcessMetaInterner,
    max_procs: usize,
    sc: &mut CompactScratch,
) -> usize {
    let orig_len = rows.len();
    sc.keep.clear();
    sc.keep.resize(orig_len, false);
    sc.by_pid.clear();
    sc.by_pid.reserve(orig_len.saturating_sub(sc.by_pid.len()));
    sc.by_cpu.clear();
    sc.by_cpu.reserve(orig_len.saturating_sub(sc.by_cpu.len()));
    sc.scratch.clear();
    sc.scratch
        .reserve(orig_len.saturating_sub(sc.scratch.len()));
    sc.sessions.clear();
    sc.seeds.clear();

    let meta_of = |idx: usize| -> Option<(&CompactProcessRow, ProcessMetaKey)> {
        let row = rows.get(idx)?;
        let meta = proc_meta.get(row.meta_id)?;
        Some((row, meta))
    };

    for idx in 0..orig_len {
        let Some((_, meta)) = meta_of(idx) else {
            return 0;
        };
        let _ = sc.by_pid.insert(meta.pid.get(), idx);
        sc.by_cpu.push(idx);
        sc.scratch.push(idx);
    }

    sc.by_cpu.sort_by(|a, b| {
        let (Some((ra, ma)), Some((rb, mb))) = (meta_of(*a), meta_of(*b)) else {
            return std::cmp::Ordering::Equal;
        };
        cmp_compact_row_cpu(ra, ma, rb, mb)
    });

    let mut kept_count = mark_critical_compact_rows(rows, proc_meta, sc);
    let domain_quota = (max_procs / 4).max(1);
    let cpu_of = |r: &CompactProcessRow| NonNegF32::new(f32::from_bits(r.cpu_pct_bits));

    sc.scratch.sort_by(|a, b| {
        let (Some((ra, ma)), Some((rb, mb))) = (meta_of(*a), meta_of(*b)) else {
            return std::cmp::Ordering::Equal;
        };
        rb.rss_bytes
            .cmp(&ra.rss_bytes)
            .then_with(|| cpu_of(rb).cmp(&cpu_of(ra)))
            .then_with(|| ma.pid.cmp(&mb.pid))
    });
    kept_count = mark_top_candidates(
        &sc.scratch,
        domain_quota,
        max_procs,
        kept_count,
        &mut sc.keep,
        |_| true,
    );

    sc.scratch.sort_by(|a, b| {
        let (Some((ra, ma)), Some((rb, mb))) = (meta_of(*a), meta_of(*b)) else {
            return std::cmp::Ordering::Equal;
        };
        rb.io_bytes_per_sec
            .cmp(&ra.io_bytes_per_sec)
            .then_with(|| cpu_of(rb).cmp(&cpu_of(ra)))
            .then_with(|| rb.rss_bytes.cmp(&ra.rss_bytes))
            .then_with(|| ma.pid.cmp(&mb.pid))
    });
    kept_count = mark_top_candidates(
        &sc.scratch,
        domain_quota,
        max_procs,
        kept_count,
        &mut sc.keep,
        |idx| rows.get(idx).is_some_and(|r| r.io_bytes_per_sec > 0),
    );

    sc.scratch.sort_by(|a, b| {
        let (Some((ra, ma)), Some((rb, mb))) = (meta_of(*a), meta_of(*b)) else {
            return std::cmp::Ordering::Equal;
        };
        rb.vram_bytes
            .cmp(&ra.vram_bytes)
            .then_with(|| cpu_of(rb).cmp(&cpu_of(ra)))
            .then_with(|| rb.rss_bytes.cmp(&ra.rss_bytes))
            .then_with(|| ma.pid.cmp(&mb.pid))
    });
    kept_count = mark_top_candidates(
        &sc.scratch,
        domain_quota,
        max_procs,
        kept_count,
        &mut sc.keep,
        |idx| rows.get(idx).is_some_and(|r| r.vram_bytes > 0),
    );

    let _ = mark_top_candidates(
        &sc.by_cpu,
        max_procs,
        max_procs,
        kept_count,
        &mut sc.keep,
        |_| true,
    );

    retain_compact_ancestors(rows, proc_meta, sc);
    let retained = sc.keep.iter().filter(|&&selected| selected).count();
    orig_len.saturating_sub(retained)
}

fn select_kept_indices(procs: &[CompactProcKey<'_>], max_procs: usize) -> (Vec<bool>, usize) {
    let orig_len = procs.len();
    if orig_len <= max_procs {
        return (vec![true; orig_len], 0);
    }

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
    let dropped = orig_len.saturating_sub(retained);
    (keep, dropped)
}

/// Compacts `snapshot.processes` to at most `max_procs` multi-domain pressure culprits
/// (reserving top RSS, I/O, VRAM, and CPU slots) plus lens-critical representatives and
/// parent-PID ancestor chains, shrinking excess capacity and recording omitted count.
pub fn compact_snapshot_processes(snapshot: &mut SystemSnapshot, max_procs: usize) {
    let orig_len = snapshot.processes.len();
    if orig_len <= max_procs {
        return;
    }

    let keys: Vec<CompactProcKey<'_>> = snapshot
        .processes
        .iter()
        .map(|p| CompactProcKey {
            pid: p.pid,
            ppid: p.ppid,
            session_tag: p.session_tag.as_deref(),
            cpu_pct: p.cpu_pct,
            rss: p.rss,
            vram: p.vram,
            io_bytes_per_sec: p.io_bytes_per_sec,
        })
        .collect();
    let (keep, dropped) = select_kept_indices(&keys, max_procs);
    if dropped == 0 {
        return;
    }
    let retained = orig_len - dropped;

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

fn compare_proc_by_cpu(procs: &[CompactProcKey<'_>], a: usize, b: usize) -> std::cmp::Ordering {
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

fn compare_proc_by_rss(procs: &[CompactProcKey<'_>], a: usize, b: usize) -> std::cmp::Ordering {
    let (Some(pa), Some(pb)) = (procs.get(a), procs.get(b)) else {
        return std::cmp::Ordering::Equal;
    };
    pb.rss
        .cmp(&pa.rss)
        .then_with(|| pb.cpu_pct.cmp(&pa.cpu_pct))
        .then_with(|| pa.pid.cmp(&pb.pid))
}

fn compare_proc_by_io(procs: &[CompactProcKey<'_>], a: usize, b: usize) -> std::cmp::Ordering {
    let (Some(pa), Some(pb)) = (procs.get(a), procs.get(b)) else {
        return std::cmp::Ordering::Equal;
    };
    pb.io_bytes_per_sec
        .cmp(&pa.io_bytes_per_sec)
        .then_with(|| pb.cpu_pct.cmp(&pa.cpu_pct))
        .then_with(|| pb.rss.cmp(&pa.rss))
        .then_with(|| pa.pid.cmp(&pb.pid))
}

fn compare_proc_by_vram(procs: &[CompactProcKey<'_>], a: usize, b: usize) -> std::cmp::Ordering {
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
    procs: &[CompactProcKey<'_>],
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
            && let Some(tag) = p.session_tag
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
    procs: &[CompactProcKey<'_>],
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
