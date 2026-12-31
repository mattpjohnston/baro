use baro_core::comparison::{BaselinePeriod, Comparison, compare, peak_pair, preceding_healthy};

use super::{GuiState, PlaybackMode};

#[derive(Debug, Clone, Copy)]
pub(super) struct ComparisonPin {
    timestamp_ms: u64,
    period: Option<BaselinePeriod>,
}

#[derive(Debug)]
pub enum Panel {
    About,
    Guide,
    Example(Box<Comparison>),
    Lenses {
        original: usize,
        undo: Option<usize>,
    },
    Hosts {
        original: usize,
        selected: usize,
    },
    Changes(Box<Comparison>),
    Notice(&'static str),
}

impl GuiState {
    #[must_use]
    pub fn changes(&self) -> Option<&Comparison> {
        match &self.panel {
            Some(Panel::Changes(report)) => Some(report),
            _ => None,
        }
    }

    #[must_use]
    pub const fn pinned_time(&self) -> Option<u64> {
        match self.pinned_time {
            Some(pin) => Some(pin.timestamp_ms),
            None => None,
        }
    }

    #[must_use]
    pub const fn comparison_error(&self) -> Option<&'static str> {
        match &self.panel {
            Some(Panel::Notice(message)) => Some(message),
            _ => None,
        }
    }

    pub fn dismiss_panel(&mut self) {
        if let Some(Panel::Lenses { original, undo }) = self.panel.take() {
            self.lens = original;
            self.undo_lens = undo;
            let scrubbed = self.is_scrubbed();
            self.recompute_workloads(scrubbed);
        }
    }

    /// Opens the interactive host picker panel (for narrow/collapsed-rail viewports).
    pub fn open_host_picker(&mut self) {
        self.close_palette();
        self.dismiss_panel();
        self.panel = Some(Panel::Hosts {
            original: self.active_host,
            selected: self.active_host,
        });
    }

    /// Moves the highlighted host inside [`Panel::Hosts`] without closing the picker.
    pub fn step_host_picker(&mut self, delta: isize) {
        let count = self.peers.len();
        if count == 0 {
            return;
        }
        if let Some(Panel::Hosts { selected, .. }) = &mut self.panel {
            let next = if delta >= 0 {
                selected
                    .saturating_add(delta.unsigned_abs())
                    .min(count.saturating_sub(1))
            } else {
                selected.saturating_sub(delta.unsigned_abs())
            };
            *selected = next;
        }
    }

    /// Confirms the currently highlighted host inside [`Panel::Hosts`] and closes the picker.
    pub fn keep_host_picker(&mut self) {
        if let Some(Panel::Hosts { selected, .. }) = self.panel.take() {
            self.select_host(selected);
        }
    }

    /// Commits a clicked host index from [`Panel::Hosts`] and closes the picker even if already active.
    pub fn commit_host_picker(&mut self, idx: usize) {
        self.panel = None;
        self.select_host(idx);
    }

    pub fn keep_preview(&mut self) {
        if let Some(Panel::Lenses { original, undo }) = self.panel.take() {
            self.undo_lens = if original == self.lens {
                undo
            } else {
                Some(original)
            };
            if self.lens != original {
                self.commit_live_lens(self.lens);
            }
            let scrubbed = self.is_scrubbed();
            self.recompute_workloads(scrubbed);
        }
    }

    pub(super) fn pin_sample(&mut self) {
        self.panel = None;
        if self.pinned_time.take().is_some() {
            self.release_auto_hold_if_done();
            return;
        }
        let Some(frame) = self.active_snapshot() else {
            self.panel = Some(Panel::Notice("Waiting for a sample to pin."));
            return;
        };
        self.pinned_time = Some(ComparisonPin {
            timestamp_ms: frame.timestamp_ms,
            period: None,
        });
        if !self.is_scrubbed() {
            self.toggle_pause();
        }
    }

    pub(super) fn compare_selected(&mut self) {
        let Some(at) = self.active_index() else {
            self.panel = Some(Panel::Notice("No sample available to compare."));
            return;
        };
        let (before, period) = if let Some(pin) = self.pinned_time {
            let time = pin.timestamp_ms;
            let Some(index) = self.history.exact_index(time) else {
                self.pinned_time = None;
                self.release_auto_hold_if_done();
                self.panel = Some(Panel::Notice(
                    "The pin left local history. Pin another sample.",
                ));
                return;
            };
            (index, pin.period)
        } else {
            let Some(index) = preceding_healthy(&self.history, at) else {
                self.panel = Some(Panel::Notice(
                    "No earlier unconstrained sample. Pin an earlier reading to compare.",
                ));
                return;
            };
            (index.index, Some(index.period))
        };
        self.show_pair(before, at, period);
    }

    pub(crate) fn show_example(&mut self) {
        use baro_core::history::HistoryStore;
        use baro_core::sim::{SimCollector, SimScenario};

        let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
        let frames = sim.preseed_history(120);
        let Some(capacity) = std::num::NonZeroUsize::new(frames.len()) else {
            return;
        };
        let mut history = HistoryStore::new(capacity);
        for snapshot in frames {
            history.push(snapshot);
        }
        let report = peak_pair(&history).and_then(|(a, b)| {
            let before = history.get(a.index)?;
            let after = history.get(b)?;
            compare(&before, &after).map(|report| report.with_baseline_period(Some(a.period)))
        });
        self.panel = Some(
            report.map_or(Panel::Notice("Example unavailable."), |report| {
                Panel::Example(Box::new(report))
            }),
        );
    }

    pub(super) fn compare_peak(&mut self) {
        if let Some((before, after)) = peak_pair(&self.history) {
            self.show_pair(before.index, after, Some(before.period));
        } else {
            self.panel = Some(Panel::Notice(
                "No incident with an earlier unconstrained sample in local history.",
            ));
        }
    }

    fn show_pair(&mut self, before: usize, after: usize, period: Option<BaselinePeriod>) {
        let pair = self.history.get(before).zip(self.history.get(after));
        let Some(report) = pair.and_then(|(a, b)| compare(&a, &b)) else {
            self.panel = Some(Panel::Notice("Choose a later sample on the same host."));
            return;
        };
        self.playback = PlaybackMode::Scrubbed {
            timestamp_ms: report.after_ms,
        };
        let report = report.with_baseline_period(period);
        self.pinned_time = Some(ComparisonPin {
            timestamp_ms: report.before_ms,
            period,
        });
        self.panel = Some(Panel::Changes(Box::new(report)));
        self.compact_released_history();
        self.recompute_workloads(true);
    }
}
