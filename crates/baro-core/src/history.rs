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
        let cap = NonZeroUsize::MIN.saturating_add(299);
        Self::new(cap)
    }

    /// Creates a ring buffer sized for 15 minutes at 1 Hz (900 frames).
    #[must_use]
    pub fn default_fifteen_minutes() -> Self {
        let cap = NonZeroUsize::MIN.saturating_add(899);
        Self::new(cap)
    }

    /// Returns chronological snapshots strictly newer than `since_ts_ms` (or all retained frames when `None`).
    #[must_use]
    pub fn backfill_since(&self, since_ts_ms: Option<u64>) -> Vec<SystemSnapshot> {
        match since_ts_ms {
            None => self.frames.iter().cloned().collect(),
            Some(since) => {
                let start = self
                    .frames
                    .partition_point(|frame| frame.timestamp_ms <= since);
                self.frames.range(start..).cloned().collect()
            }
        }
    }

    /// Pushes a snapshot, enforcing monotonic timestamps and bounded ring capacity.
    pub fn push(&mut self, mut snapshot: SystemSnapshot) {
        if let Some(prev) = self.frames.back_mut()
            && snapshot.timestamp_ms <= prev.timestamp_ms
            && prev.timestamp_ms == u64::MAX
        {
            snapshot.timestamp_ms = u64::MAX;
            *prev = snapshot;
        } else {
            if let Some(prev) = self.frames.back()
                && snapshot.timestamp_ms <= prev.timestamp_ms
            {
                snapshot.timestamp_ms = prev.timestamp_ms.saturating_add(1);
            }
            if self.frames.len() == self.capacity.get() {
                let _ = self.frames.pop_front();
            }
            self.frames.push_back(snapshot);
        }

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

    /// Resolves the index matching `timestamp_ms`, or the oldest retained frame if evicted.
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
            .max_by(|(_, a), (_, b)| pressure_score(a).total_cmp(&pressure_score(b)))
            .map(|(idx, _)| idx)
    }

    /// Index of the highest-pressure snapshot that actually left [`HealthState::Healthy`].
    #[must_use]
    pub fn find_peak_spike_index(&self) -> Option<usize> {
        self.frames
            .iter()
            .enumerate()
            .filter(|(_, frame)| has_non_healthy_subsystem(frame))
            .max_by(|(_, a), (_, b)| pressure_score(a).total_cmp(&pressure_score(b)))
            .map(|(idx, _)| idx)
    }
}

fn has_non_healthy_subsystem(s: &SystemSnapshot) -> bool {
    let sub = crate::lens::evaluate_subsystems(s);
    !matches!(
        (sub.cpu, sub.memory, sub.gpu, sub.storage, sub.network),
        (
            crate::types::HealthState::Healthy,
            crate::types::HealthState::Healthy,
            crate::types::HealthState::Healthy,
            crate::types::HealthState::Healthy,
            crate::types::HealthState::Healthy,
        )
    )
}

fn pressure_score(s: &SystemSnapshot) -> f32 {
    let cpu_psi = s.cpu.psi.map_or(0.0, |p| {
        p.primary_some().value() + p.full_avg10.value() * 2.0
    });
    let irq_psi = s.cpu.irq_psi.map_or(0.0, |p| p.full_avg10.value());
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

    cpu_psi
        + irq_psi
        + mem_psi
        + io_psi
        + s.memory.pressure_pct.value() * 0.4
        + await_penalty
        + gpu_throttle_penalty
        + frame_penalty
}
