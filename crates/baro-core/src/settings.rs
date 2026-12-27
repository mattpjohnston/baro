use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

/// A local collector's sampling and in-memory retention settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSettings")]
pub struct DaemonSettings {
    tick_ms: u64,
    history_frames: NonZeroUsize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    tick_ms: u64,
    history_frames: usize,
}

impl TryFrom<RawSettings> for DaemonSettings {
    type Error = &'static str;

    fn try_from(value: RawSettings) -> Result<Self, Self::Error> {
        Self::new(value.tick_ms, value.history_frames)
    }
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            tick_ms: 1_000,
            history_frames: NonZeroUsize::MIN.saturating_add(899),
        }
    }
}

impl DaemonSettings {
    pub const MIN_TICK_MS: u64 = 50;
    /// Maximum sampling interval accepted for new configuration writes (60 seconds).
    pub const MAX_TICK_MS: u64 = 60_000;
    /// Maximum history capacity accepted for new configuration writes (2 hours at 1 Hz).
    /// Ring compaction (`#7`) and latest-only RPC are tracked separately; existing legacy
    /// `daemon.json` files and older peers with larger capacities remain readable via [`Self::new`].
    pub const MAX_HISTORY_FRAMES: usize = 7_200;

    /// # Errors
    /// Rejects sampling intervals outside `MIN_TICK_MS..=MAX_TICK_MS` for config writes.
    pub const fn validate_write_tick_ms(tick_ms: u64) -> Result<u64, &'static str> {
        if tick_ms < Self::MIN_TICK_MS {
            return Err("sampling interval must be at least 50 ms");
        }
        if tick_ms > Self::MAX_TICK_MS {
            return Err("sampling interval must be at most 60000 ms");
        }
        Ok(tick_ms)
    }

    /// # Errors
    /// Rejects history capacities outside `1..=MAX_HISTORY_FRAMES` for config writes.
    pub const fn validate_write_history_frames(
        history_frames: usize,
    ) -> Result<NonZeroUsize, &'static str> {
        let Some(non_zero) = NonZeroUsize::new(history_frames) else {
            return Err("history capacity must be at least one frame");
        };
        if non_zero.get() > Self::MAX_HISTORY_FRAMES {
            return Err("history capacity must be at most 7200 frames");
        }
        Ok(non_zero)
    }

    /// Constructs settings for new local or remote configuration writes, enforcing both
    /// lower bounds and practical upper write ceilings (`MAX_TICK_MS`, `MAX_HISTORY_FRAMES`).
    ///
    /// # Errors
    /// Rejects intervals outside `MIN_TICK_MS..=MAX_TICK_MS`, capacities outside
    /// `1..=MAX_HISTORY_FRAMES`, or an estimated retention overflow.
    pub fn new_validated(tick_ms: u64, history_frames: usize) -> Result<Self, &'static str> {
        let tick_ms = Self::validate_write_tick_ms(tick_ms)?;
        let history_frames = Self::validate_write_history_frames(history_frames)?;
        Self::new(tick_ms, history_frames.get())
    }

    /// Validates an existing [`DaemonSettings`] value against the write ceilings.
    ///
    /// # Errors
    /// Rejects intervals above `MAX_TICK_MS` or capacities above `MAX_HISTORY_FRAMES`.
    pub fn validate_write(self) -> Result<Self, &'static str> {
        Self::new_validated(self.tick_ms, self.history_frames.get())
    }

    /// Parses or constructs daemon settings without rejecting previously valid legacy
    /// capacities or intervals so existing `daemon.json` files and older remote peers can
    /// always be inspected, reset, or recovered.
    ///
    /// # Errors
    /// Rejects faster sampling than the daemon supports, empty history, or an
    /// estimated retention interval that cannot be expressed in milliseconds.
    pub fn new(tick_ms: u64, history_frames: usize) -> Result<Self, &'static str> {
        if tick_ms < Self::MIN_TICK_MS {
            return Err("sampling interval must be at least 50 ms");
        }
        let history_frames = NonZeroUsize::new(history_frames)
            .ok_or("history capacity must be at least one frame")?;
        tick_ms
            .checked_mul(history_frames.get() as u64)
            .ok_or("estimated retention exceeds the supported range")?;
        Ok(Self {
            tick_ms,
            history_frames,
        })
    }

    #[must_use]
    pub const fn tick_ms(self) -> u64 {
        self.tick_ms
    }

    #[must_use]
    pub const fn history_frames(self) -> usize {
        self.history_frames.get()
    }

    #[must_use]
    pub const fn capacity(self) -> NonZeroUsize {
        self.history_frames
    }

    /// Estimated coverage of a full buffer, independent of the available samples.
    #[must_use]
    pub const fn retention_ms(self) -> u64 {
        self.tick_ms * self.history_frames() as u64
    }

    #[must_use]
    pub fn retention_label(self) -> String {
        let ms = self.retention_ms();
        let secs = ms / 1_000;
        let minutes = secs / 60;
        let hours = minutes / 60;
        match ms {
            0..1_000 => format!("{ms}ms"),
            1_000..60_000 if ms.is_multiple_of(1_000) => format!("{secs}s"),
            1_000..60_000 => format!("{secs}.{:03}s", ms % 1_000),
            60_000..3_600_000 => format!("{minutes}m {}s", secs % 60),
            3_600_000..86_400_000 => format!("{hours}h {}m", minutes % 60),
            _ => format!("{}d {}h {}m", hours / 24, hours % 24, minutes % 60),
        }
    }
}
