use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::history::HistoryStore;
use baro_core::lens::{EvaluatedView, evaluate};
use baro_core::types::{HealthState, Lens, SystemSnapshot};
use baro_core::workloads::{StabilizedWorkload, WorkloadStabilizer, group_workloads};

use crate::theme::ThemeKind;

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
    pub scrub_cursor: Option<usize>,
    pub paused: bool,
    pub selected_row: usize,
    pub inspector_open: bool,
    pub input_mode: InputMode,
    pub filter_text: String,
    pub theme: ThemeKind,
    cached_workloads: Vec<StabilizedWorkload>,
}

impl AppState {
    /// Creates an empty TUI state.
    #[must_use]
    pub fn new(theme: ThemeKind) -> Self {
        Self {
            history: HistoryStore::default_five_minutes(),
            stabilizer: WorkloadStabilizer::new(),
            lens: Lens::Auto,
            scrub_cursor: None,
            paused: false,
            selected_row: 0,
            inspector_open: false,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            theme,
            cached_workloads: Vec::new(),
        }
    }

    /// Initializes TUI state with pre-seeded historical frames (e.g., `--demo`).
    #[must_use]
    pub fn with_history(frames: Vec<SystemSnapshot>, theme: ThemeKind) -> Self {
        let mut state = Self::new(theme);
        for frame in frames {
            state.push_snapshot(frame);
        }
        state
    }

    /// Appends a live snapshot into history and refreshes workload classification when unpaused.
    pub fn push_snapshot(&mut self, snapshot: SystemSnapshot) {
        self.history.push(snapshot);
        if !self.paused && self.scrub_cursor.is_none() {
            self.recompute_active_workloads();
        }
    }

    /// Index into [`HistoryStore`] currently being displayed.
    #[must_use]
    pub fn active_index(&self) -> Option<usize> {
        if self.history.is_empty() {
            return None;
        }
        let max_idx = self.history.len().saturating_sub(1);
        Some(self.scrub_cursor.unwrap_or(max_idx).min(max_idx))
    }

    /// Active snapshot (live latest or scrubbed frame).
    #[must_use]
    pub fn active_snapshot(&self) -> Option<&SystemSnapshot> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    /// Evaluated lens and health state for the active snapshot.
    #[must_use]
    pub fn evaluated(&self) -> Option<EvaluatedView> {
        self.active_snapshot().map(|s| evaluate(s, self.lens))
    }

    /// Moves the time-travel scrub cursor explicitly (`None` returns to live).
    pub fn set_scrub_cursor(&mut self, cursor: Option<usize>) {
        self.scrub_cursor = cursor.map(|c| c.min(self.history.len().saturating_sub(1)));
        self.paused = self.scrub_cursor.is_some();
        self.recompute_active_workloads();
    }

    /// Jumps to the highest-pressure frame in the ring buffer.
    pub fn jump_to_peak_spike(&mut self) {
        if let Some(peak_idx) = self.history.find_peak_pressure_index() {
            self.set_scrub_cursor(Some(peak_idx));
        }
    }

    /// Resumes live streaming at the newest frame.
    pub fn return_to_live(&mut self) {
        self.scrub_cursor = None;
        self.paused = false;
        self.recompute_active_workloads();
    }

    /// Filtered workloads respecting active substring filter.
    #[must_use]
    pub fn filtered_workloads(&self) -> Vec<&StabilizedWorkload> {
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

    /// Currently highlighted workload row.
    #[must_use]
    pub fn selected_workload(&self) -> Option<&StabilizedWorkload> {
        let list = self.filtered_workloads();
        list.get(self.selected_row).copied()
    }

    /// Processes a single keyboard event and returns whether to keep running or quit.
    pub fn handle_key(&mut self, key: KeyEvent) -> LoopAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return LoopAction::Quit;
        }

        if self.input_mode == InputMode::Filtering {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Backspace => {
                    let _ = self.filter_text.pop();
                    self.clamp_selection();
                }
                KeyCode::Char(ch) => {
                    self.filter_text.push(ch);
                    self.clamp_selection();
                }
                _ => {}
            }
            return LoopAction::Continue;
        }

        match key.code {
            KeyCode::Char('q') => return LoopAction::Quit,
            KeyCode::Char(ch @ ('1' | '2' | '3' | '4')) => {
                if let Some(lens) = Lens::from_key(ch) {
                    self.lens = lens;
                }
            }
            KeyCode::Char(' ') => {
                if self.paused || self.scrub_cursor.is_some() {
                    self.return_to_live();
                } else {
                    self.paused = true;
                    self.scrub_cursor = self.active_index();
                }
            }
            KeyCode::Char('[') => {
                if let Some(cur) = self.active_index() {
                    self.set_scrub_cursor(Some(cur.saturating_sub(1)));
                }
            }
            KeyCode::Char(']') => {
                if let Some(cur) = self.active_index() {
                    let last = self.history.len().saturating_sub(1);
                    if cur + 1 >= last {
                        self.return_to_live();
                    } else {
                        self.set_scrub_cursor(Some(cur + 1));
                    }
                }
            }
            KeyCode::Char('s') => self.jump_to_peak_spike(),
            KeyCode::Char('l' | 'L') => self.return_to_live(),
            KeyCode::Char('/') => {
                self.input_mode = InputMode::Filtering;
            }
            KeyCode::Char('f') => {
                let frozen = !self.stabilizer.is_hover_frozen();
                self.stabilizer.set_hover_frozen(frozen);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let count = self.filtered_workloads().len();
                if count > 0 {
                    self.selected_row = (self.selected_row + 1).min(count - 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_row = self.selected_row.saturating_sub(1);
            }
            KeyCode::Enter => {
                if self.selected_workload().is_some() {
                    self.inspector_open = !self.inspector_open;
                }
            }
            KeyCode::Esc => {
                if self.inspector_open {
                    self.inspector_open = false;
                } else if !self.filter_text.is_empty() {
                    self.filter_text.clear();
                    self.clamp_selection();
                }
            }
            _ => {}
        }

        LoopAction::Continue
    }

    fn recompute_active_workloads(&mut self) {
        let Some(snap) = self.active_snapshot().cloned() else {
            self.cached_workloads.clear();
            return;
        };
        let eval = evaluate(&snap, self.lens);
        let is_pressured = eval.health != HealthState::Healthy;
        let groups = group_workloads(&snap.processes);
        self.cached_workloads = self.stabilizer.update(groups, is_pressured);
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        let count = self.filtered_workloads().len();
        if count == 0 {
            self.selected_row = 0;
        } else if self.selected_row >= count {
            self.selected_row = count - 1;
        }
    }
}
