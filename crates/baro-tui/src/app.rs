use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::history::HistoryStore;
use baro_core::lens::{EvaluatedView, evaluate};
use baro_core::types::{Lens, SystemSnapshot};
use baro_core::workloads::{
    StabilizedWorkload, WorkloadStabilizer, classify_historical, group_workloads,
};

use crate::theme::{ThemeKind, ThemePalette};

/// Outcome of handling a keyboard event in the TUI loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    Ignore,
    Redraw,
    Quit,
}

/// Interactive input mode for the bottom status/filter line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    Filtering,
}

/// Playback cursor state eliminating invalid `paused` + `scrub_timestamp_ms` combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackMode {
    #[default]
    Live,
    Scrubbed {
        timestamp_ms: u64,
    },
}

/// Pure, testable TUI state machine.
#[derive(Debug)]
pub struct AppState {
    pub history: HistoryStore,
    pub stabilizer: WorkloadStabilizer,
    pub lens: Lens,
    pub playback: PlaybackMode,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    pub input_mode: InputMode,
    pub filter_text: String,
    pub palette: ThemePalette,
    pub last_poll_error: Option<String>,
    cached_workloads: Vec<StabilizedWorkload>,
}

impl AppState {
    /// Creates an empty TUI state with a built-in [`ThemeKind`].
    #[must_use]
    pub fn new(theme: ThemeKind) -> Self {
        Self::with_palette(ThemePalette::from_kind(theme))
    }

    /// Creates an empty TUI state with an explicit [`ThemePalette`].
    #[must_use]
    pub fn with_palette(palette: ThemePalette) -> Self {
        Self {
            history: HistoryStore::default_five_minutes(),
            stabilizer: WorkloadStabilizer::new(),
            lens: Lens::Auto,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            palette,
            last_poll_error: None,
            cached_workloads: Vec::new(),
        }
    }

    /// Initializes TUI state with pre-seeded historical frames (e.g., `--demo`).
    #[must_use]
    pub fn with_history(frames: Vec<SystemSnapshot>, palette: ThemePalette) -> Self {
        let mut state = Self::with_palette(palette);
        for frame in frames {
            state.push_snapshot(frame);
        }
        state
    }

    /// Whether playback is currently paused / pinned at a scrubbed frame.
    #[must_use]
    pub const fn is_scrubbed(&self) -> bool {
        matches!(self.playback, PlaybackMode::Scrubbed { .. })
    }

    /// Pinned timestamp in milliseconds when scrubbed.
    #[must_use]
    pub const fn scrub_timestamp_ms(&self) -> Option<u64> {
        match self.playback {
            PlaybackMode::Live => None,
            PlaybackMode::Scrubbed { timestamp_ms } => Some(timestamp_ms),
        }
    }

    /// Appends a live snapshot into history and updates workloads cleanly without scrub drift.
    pub fn push_snapshot(&mut self, snapshot: SystemSnapshot) {
        self.last_poll_error = None;
        let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
        self.history.push(snapshot);
        match self.playback {
            PlaybackMode::Live => self.recompute_workloads(false),
            PlaybackMode::Scrubbed { .. } => {
                // If the pinned frame was evicted off the left edge, re-evaluate the new oldest frame.
                if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                    self.recompute_workloads(true);
                }
            }
        }
    }

    /// Index into [`HistoryStore`] currently displayed (resolved by timestamp when scrubbed).
    #[must_use]
    pub fn active_index(&self) -> Option<usize> {
        if self.history.is_empty() {
            return None;
        }
        match self.playback {
            PlaybackMode::Live => Some(self.history.len().saturating_sub(1)),
            PlaybackMode::Scrubbed { timestamp_ms } => {
                self.history.index_by_timestamp(timestamp_ms)
            }
        }
    }

    /// Active snapshot (live latest or scrubbed historical frame).
    #[must_use]
    pub fn active_snapshot(&self) -> Option<&SystemSnapshot> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    /// Evaluated lens, subsystem health, and anomaly view for the active snapshot.
    #[must_use]
    pub fn evaluated(&self) -> Option<EvaluatedView> {
        self.active_snapshot().map(|s| evaluate(s, self.lens))
    }

    /// Moves the time-travel scrub cursor to frame `index` (`None` returns to live).
    pub fn set_scrub_index(&mut self, index: Option<usize>) {
        if let Some(idx) = index {
            let clamped = idx.min(self.history.len().saturating_sub(1));
            if let Some(snap) = self.history.get(clamped) {
                self.playback = PlaybackMode::Scrubbed {
                    timestamp_ms: snap.timestamp_ms,
                };
                self.recompute_workloads(true);
            }
        } else {
            self.return_to_live();
        }
    }

    /// Jumps directly to the highest-pressure frame in the ring buffer.
    pub fn jump_to_peak_spike(&mut self) {
        if let Some(peak_idx) = self.history.find_peak_pressure_index() {
            self.set_scrub_index(Some(peak_idx));
        }
    }

    /// Resumes live streaming at the newest frame.
    pub fn return_to_live(&mut self) {
        self.playback = PlaybackMode::Live;
        self.recompute_workloads(false);
    }

    /// Canonical display-ordered workload rows shared identically by renderer and selection.
    #[must_use]
    pub fn display_workloads(&self) -> Vec<&StabilizedWorkload> {
        let needle = self.filter_text.trim().to_ascii_lowercase();
        self.cached_workloads
            .iter()
            .filter(|w| {
                needle.is_empty()
                    || w.group.label.to_ascii_lowercase().contains(&needle)
                    || w.group.directory.to_ascii_lowercase().contains(&needle)
                    || w.group
                        .session_tag
                        .as_deref()
                        .is_some_and(|tag| tag.to_ascii_lowercase().contains(&needle))
                    || w.group
                        .members
                        .iter()
                        .any(|m| m.name.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Index of the currently selected workload within [`Self::display_workloads`].
    #[must_use]
    pub fn selected_display_index(&self) -> Option<usize> {
        let rows = self.display_workloads();
        if rows.is_empty() {
            return None;
        }
        if let Some(sel_id) = &self.selected_workload_id
            && let Some(pos) = rows.iter().position(|w| &w.group.id == sel_id)
        {
            return Some(pos);
        }
        Some(0)
    }

    /// Currently highlighted workload row.
    #[must_use]
    pub fn selected_workload(&self) -> Option<&StabilizedWorkload> {
        let rows = self.display_workloads();
        let idx = self.selected_display_index()?;
        rows.get(idx).copied()
    }

    /// Processes one keyboard event while filtering release/duplicate repeats and invalid modifiers.
    pub fn handle_key(&mut self, key: KeyEvent) -> LoopAction {
        if key.kind == KeyEventKind::Release {
            return LoopAction::Ignore;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return LoopAction::Quit;
        }

        if self.input_mode == InputMode::Filtering {
            return self.handle_filter_key(key);
        }

        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if key.kind == KeyEventKind::Repeat {
            if !plain_mod {
                return LoopAction::Ignore;
            }
            return self.handle_repeat_key(key.code);
        }

        match key.code {
            KeyCode::Char('q') if plain_mod => return LoopAction::Quit,
            KeyCode::Char(ch @ ('1' | '2' | '3' | '4')) if plain_mod => {
                if let Some(lens) = Lens::from_key(ch) {
                    self.lens = lens;
                    return LoopAction::Redraw;
                }
                return LoopAction::Ignore;
            }
            KeyCode::Char(' ') if plain_mod => {
                if self.is_scrubbed() {
                    self.return_to_live();
                } else {
                    self.set_scrub_index(self.active_index());
                }
                return LoopAction::Redraw;
            }
            KeyCode::Char('[') if plain_mod => {
                self.step_scrub(-1);
                return LoopAction::Redraw;
            }
            KeyCode::Char(']') if plain_mod => {
                self.step_scrub(1);
                return LoopAction::Redraw;
            }
            KeyCode::Char('s') if plain_mod => {
                self.jump_to_peak_spike();
                return LoopAction::Redraw;
            }
            KeyCode::Char('l' | 'L') if plain_mod => {
                self.return_to_live();
                return LoopAction::Redraw;
            }
            KeyCode::Char('/') if plain_mod => {
                self.input_mode = InputMode::Filtering;
                return LoopAction::Redraw;
            }
            KeyCode::Char('f') if plain_mod => {
                let frozen = !self.stabilizer.is_hover_frozen();
                self.stabilizer.set_hover_frozen(frozen);
                return LoopAction::Redraw;
            }
            KeyCode::Down | KeyCode::Char('j') if plain_mod => {
                self.move_selection(1);
                return LoopAction::Redraw;
            }
            KeyCode::Up | KeyCode::Char('k') if plain_mod => {
                self.move_selection(-1);
                return LoopAction::Redraw;
            }
            KeyCode::Enter if plain_mod => {
                if self.selected_workload().is_some() {
                    self.inspector_open = !self.inspector_open;
                    return LoopAction::Redraw;
                }
            }
            KeyCode::Esc if plain_mod => {
                if self.inspector_open {
                    self.inspector_open = false;
                    return LoopAction::Redraw;
                } else if !self.filter_text.is_empty() {
                    self.filter_text.clear();
                    self.reconcile_selection();
                    return LoopAction::Redraw;
                }
            }
            _ => {}
        }

        LoopAction::Ignore
    }

    fn handle_repeat_key(&mut self, code: KeyCode) -> LoopAction {
        match code {
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                LoopAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                LoopAction::Redraw
            }
            KeyCode::Char('[') => {
                self.step_scrub(-1);
                LoopAction::Redraw
            }
            KeyCode::Char(']') => {
                self.step_scrub(1);
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Esc | KeyCode::Enter if key.kind == KeyEventKind::Press => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            KeyCode::Backspace => {
                let _ = self.filter_text.pop();
                self.reconcile_selection();
                LoopAction::Redraw
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.filter_text.clear();
                self.reconcile_selection();
                LoopAction::Redraw
            }
            KeyCode::Char(ch) if plain_mod && key.kind == KeyEventKind::Press => {
                self.filter_text.push(ch);
                self.reconcile_selection();
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn step_scrub(&mut self, delta: isize) {
        let Some(cur) = self.active_index() else {
            return;
        };
        let last = self.history.len().saturating_sub(1);
        let next = cur.saturating_add_signed(delta).min(last);
        if delta > 0 && next >= last {
            self.return_to_live();
        } else {
            self.set_scrub_index(Some(next));
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let rows = self.display_workloads();
        let count = rows.len();
        if count == 0 {
            self.selected_workload_id = None;
            return;
        }
        let cur = self.selected_display_index().unwrap_or(0);
        let next = cur.saturating_add_signed(delta).min(count - 1);
        self.selected_workload_id = rows.get(next).map(|w| w.group.id.clone());
    }

    fn recompute_workloads(&mut self, historical: bool) {
        let Some(snap) = self.active_snapshot() else {
            self.cached_workloads.clear();
            self.selected_workload_id = None;
            return;
        };
        let eval = evaluate(snap, self.lens);
        let groups = group_workloads(&snap.processes);
        self.cached_workloads = if historical {
            classify_historical(groups, eval.pressure_context)
        } else {
            self.stabilizer.update(groups, eval.pressure_context)
        };
        self.reconcile_selection();
    }

    fn reconcile_selection(&mut self) {
        let rows = self.display_workloads();
        if rows.is_empty() {
            self.selected_workload_id = None;
            return;
        }
        let still_exists = self
            .selected_workload_id
            .as_ref()
            .is_some_and(|id| rows.iter().any(|w| &w.group.id == id));
        if !still_exists {
            self.selected_workload_id = rows.first().map(|w| w.group.id.clone());
        }
    }
}
