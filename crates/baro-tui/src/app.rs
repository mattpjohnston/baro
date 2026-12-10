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
    Continue,
    Quit,
}

/// Interactive input mode for the bottom status/filter line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    Filtering,
}

/// Pure, testable TUI state machine.
#[derive(Debug)]
pub struct AppState {
    pub history: HistoryStore,
    pub stabilizer: WorkloadStabilizer,
    pub lens: Lens,
    pub scrub_timestamp_ms: Option<u64>,
    pub paused: bool,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    pub input_mode: InputMode,
    pub filter_text: String,
    pub palette: ThemePalette,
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
            scrub_timestamp_ms: None,
            paused: false,
            selected_workload_id: None,
            inspector_open: false,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            palette,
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

    /// Appends a live snapshot into history and updates workloads cleanly without scrub drift.
    pub fn push_snapshot(&mut self, snapshot: SystemSnapshot) {
        let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
        self.history.push(snapshot);
        if !self.paused && self.scrub_timestamp_ms.is_none() {
            self.recompute_workloads(false);
        } else if let Some(pinned_ts) = self.scrub_timestamp_ms
            && self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts
        {
            // Pinned frame was evicted off the left edge; refresh historical workloads to match.
            self.scrub_timestamp_ms = Some(pinned_ts);
            self.recompute_workloads(true);
        }
    }

    /// Index into [`HistoryStore`] currently displayed (resolved by timestamp when scrubbed).
    #[must_use]
    pub fn active_index(&self) -> Option<usize> {
        if self.history.is_empty() {
            return None;
        }
        if let Some(ts) = self.scrub_timestamp_ms {
            self.history.index_by_timestamp(ts)
        } else {
            Some(self.history.len().saturating_sub(1))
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
            self.scrub_timestamp_ms = self.history.get(clamped).map(|s| s.timestamp_ms);
            self.paused = true;
            self.recompute_workloads(true);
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
        self.scrub_timestamp_ms = None;
        self.paused = false;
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
            return LoopAction::Continue;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return LoopAction::Quit;
        }

        if self.input_mode == InputMode::Filtering {
            return self.handle_filter_key(key);
        }

        if key.kind == KeyEventKind::Repeat {
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
                KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
                KeyCode::Char('[') => self.step_scrub(-1),
                KeyCode::Char(']') => self.step_scrub(1),
                _ => {}
            }
            return LoopAction::Continue;
        }

        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Char('q') if plain_mod => return LoopAction::Quit,
            KeyCode::Char(ch @ ('1' | '2' | '3' | '4')) if plain_mod => {
                if let Some(lens) = Lens::from_key(ch) {
                    self.lens = lens;
                    self.recompute_workloads(self.scrub_timestamp_ms.is_some());
                }
            }
            KeyCode::Char(' ') if plain_mod => {
                if self.paused || self.scrub_timestamp_ms.is_some() {
                    self.return_to_live();
                } else {
                    self.set_scrub_index(self.active_index());
                }
            }
            KeyCode::Char('[') if plain_mod => self.step_scrub(-1),
            KeyCode::Char(']') if plain_mod => self.step_scrub(1),
            KeyCode::Char('s') if plain_mod => self.jump_to_peak_spike(),
            KeyCode::Char('l' | 'L') if plain_mod => self.return_to_live(),
            KeyCode::Char('/') if plain_mod => {
                self.input_mode = InputMode::Filtering;
            }
            KeyCode::Char('f') if plain_mod => {
                let frozen = !self.stabilizer.is_hover_frozen();
                self.stabilizer.set_hover_frozen(frozen);
            }
            KeyCode::Down => self.move_selection(1),
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('j') if plain_mod => self.move_selection(1),
            KeyCode::Char('k') if plain_mod => self.move_selection(-1),
            KeyCode::Enter if plain_mod => {
                if self.selected_workload().is_some() {
                    self.inspector_open = !self.inspector_open;
                }
            }
            KeyCode::Esc if plain_mod => {
                if self.inspector_open {
                    self.inspector_open = false;
                } else if !self.filter_text.is_empty() {
                    self.filter_text.clear();
                    self.reconcile_selection();
                }
            }
            _ => {}
        }

        LoopAction::Continue
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Esc | KeyCode::Enter if key.kind == KeyEventKind::Press => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Backspace => {
                let _ = self.filter_text.pop();
                self.reconcile_selection();
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.filter_text.clear();
                self.reconcile_selection();
            }
            KeyCode::Char(ch) if plain_mod && key.kind == KeyEventKind::Press => {
                self.filter_text.push(ch);
                self.reconcile_selection();
            }
            _ => {}
        }
        LoopAction::Continue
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
