use std::collections::VecDeque;
use std::num::NonZeroUsize;

use crate::types::SystemSnapshot;

/// Fixed-capacity ring buffer storing recent [`SystemSnapshot`] history for time-travel scrubbing.
#[derive(Debug, Clone)]
pub struct HistoryStore {
    frames: VecDeque<SystemSnapshot>,
    capacity: NonZeroUsize,
}

impl HistoryStore {
    /// Creates an empty ring buffer with a non-zero frame capacity.
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            frames: VecDeque::with_capacity(capacity.get()),
            capacity,
        }
    }

    /// Creates a ring buffer sized for 5 minutes at 1 Hz (300 frames).
    #[must_use]
    pub fn default_five_minutes() -> Self {
        // 300 is strictly non-zero.
        let cap = NonZeroUsize::MIN.saturating_add(299);
        Self::new(cap)
    }

    /// Pushes a snapshot, enforcing monotonic timestamps and bounded ring capacity.
    pub fn push(&mut self, mut snapshot: SystemSnapshot) {
        if let Some(prev) = self.frames.back()
            && snapshot.timestamp_ms <= prev.timestamp_ms
        {
            snapshot.timestamp_ms = prev.timestamp_ms.saturating_add(1);
        }

        if self.frames.len() == self.capacity.get() {
            let _ = self.frames.pop_front();
        }
        self.frames.push_back(snapshot);

        debug_assert!(self.frames.len() <= self.capacity.get());
        debug_assert!(
            self.frames
                .iter()
                .zip(self.frames.iter().skip(1))
                .all(|(a, b)| a.timestamp_ms < b.timestamp_ms)
        );
    }

    /// Most recent snapshot.
    #[must_use]
    pub fn latest(&self) -> Option<&SystemSnapshot> {
        self.frames.back()
    }

    /// Snapshot at index `0..len()`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&SystemSnapshot> {
        self.frames.get(index)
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
        self.frames.iter()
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
                pressure_score(a)
                    .partial_cmp(&pressure_score(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(idx, _)| idx)
    }
}

fn pressure_score(s: &SystemSnapshot) -> f32 {
    let cpu_psi = s.cpu.psi.map_or(0.0, |p| p.some_avg10.value());
    let mem_psi = s
        .memory
        .psi
        .map_or(0.0, |p| p.some_avg10.value() + p.full_avg10.value() * 2.0);
    let io_psi = s
        .storage
        .psi
        .map_or(0.0, |p| p.some_avg10.value() + p.full_avg10.value() * 2.0);
    let frame_penalty = s
        .frame
        .as_ref()
        .map_or(0.0, |f| (f.frametime_ms.value() - 10.0).max(0.0) * 3.0);

    cpu_psi + mem_psi + io_psi + s.memory.pressure_pct.value() * 0.4 + frame_penalty
}
