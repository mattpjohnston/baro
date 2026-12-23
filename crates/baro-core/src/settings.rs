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

    /// # Errors
    /// Rejects faster sampling than the daemon supports, empty history or an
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
