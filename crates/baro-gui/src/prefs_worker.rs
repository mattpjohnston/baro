//! Dedicated FIFO background OS worker thread for GUI shared client preferences I/O.
//!
//! Runs all `preferences.json` reads, reloads, and atomic compare-and-swap saves strictly
//! one-at-a-time off the GPUI UI thread, coalesces rapid follow-up saves directly on the worker
//! thread without foreground round-trips, bridges completed events via a `Waker`-driven queue,
//! and provides synchronous bounded `flush_blocking` on a `Condvar` for quit paths.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baro_core::preferences::ClientPreferences;
use barod::preferences::{
    ClientPreferencesTarget, load_client_preferences_for, save_client_preferences_for,
};

use crate::personalize::{CliPreferenceOverrides, Personalization, PersonalizationMask};

/// Result of flushing pending GUI preferences saves before exiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiPrefsFlushOutcome {
    Clean,
    Conflict(String),
    Failed(String),
    TimedOut,
}

impl GuiPrefsFlushOutcome {
    /// Whether all pending preferences saves succeeded with no unresolved conflict or error.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        matches!(self, Self::Clean)
    }

    /// Actionable `stderr` diagnostic when exit flush did not complete cleanly.
    #[must_use]
    pub fn warning_message(&self) -> Option<String> {
        match self {
            Self::Clean => None,
            Self::Conflict(msg) => Some(format!(
                "baro-gui: warning: preferences save conflicted on quit ({msg}); last valid file was preserved."
            )),
            Self::Failed(msg) => Some(format!(
                "baro-gui: warning: could not save preferences on quit ({msg})."
            )),
            Self::TimedOut => Some(String::from(
                "baro-gui: warning: timed out waiting for preferences.json save to finish on quit.",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerOpKind {
    Poll,
    Reload(u64),
    Save,
}

/// Field-level edits made while an async Reload is queued or executing, merged directly on the
/// worker thread so quitting mid-reload still persists them with zero foreground round-trip.
#[derive(Debug, Clone)]
pub(crate) struct PendingReloadDelta {
    pub reload_id: u64,
    pub user_edit_epoch: u64,
    pub dirty_mask: PersonalizationMask,
    pub prefs: Personalization,
    pub cli_overrides: CliPreferenceOverrides,
    pub success_notice: Option<String>,
}

impl PendingReloadDelta {
    fn empty(reload_id: u64) -> Self {
        Self {
            reload_id,
            user_edit_epoch: 0,
            dirty_mask: PersonalizationMask::EMPTY,
            prefs: Personalization::default(),
            cli_overrides: CliPreferenceOverrides::default(),
            success_notice: None,
        }
    }
}

#[derive(Debug, Clone)]
struct CompletedReload {
    reload_id: u64,
    target: ClientPreferencesTarget,
    latest: ClientPreferences,
    delta: PendingReloadDelta,
}

/// Request queued for the dedicated preferences worker to reload from disk.
#[derive(Debug, Clone)]
pub(crate) struct ReloadRequest {
    pub generation: u64,
    pub reload_id: u64,
    pub user_edit_epoch: u64,
    pub target: ClientPreferencesTarget,
    pub has_unresolved_edits: bool,
    pub sync_error_worker_seq: u64,
}

/// Request queued for the dedicated preferences worker to persist desktop/shared edits.
#[derive(Debug, Clone)]
pub(crate) struct PendingSaveRequest {
    pub generation: u64,
    pub user_edit_epoch: u64,
    pub target: ClientPreferencesTarget,
    /// When `Some`, this is an explicit overwrite/retry bound to the exact reviewed disk baseline.
    pub reviewed_baseline: Option<ClientPreferences>,
    pub prefs: Personalization,
    pub cli_overrides: CliPreferenceOverrides,
    pub success_notice: Option<String>,
}

#[derive(Debug, Clone)]
enum WorkerTask {
    Poll {
        generation: u64,
        poll_invalidation_epoch: u64,
        target: ClientPreferencesTarget,
    },
    Reload {
        generation: u64,
        reload_id: u64,
        target: ClientPreferencesTarget,
    },
    Save(PendingSaveRequest),
}

/// Completed preferences worker event delivered back to [`crate::view::BaroGuiView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GuiPrefsEvent {
    Polled {
        generation: u64,
        poll_invalidation_epoch: u64,
        result: Result<ClientPreferences, String>,
    },
    Reloaded {
        generation: u64,
        reload_id: u64,
        clean_seq: u64,
        result: Result<ClientPreferences, String>,
    },
    Saved {
        generation: u64,
        user_edit_epoch: u64,
        saved: ClientPreferences,
        success_notice: Option<String>,
    },
    Conflict {
        generation: u64,
        clean_seq: u64,
        latest: ClientPreferences,
    },
    ReadError {
        generation: u64,
        clean_seq: u64,
        message: String,
    },
    WriteFailed {
        generation: u64,
        clean_seq: u64,
        message: String,
    },
}

enum SaveAttemptOutcome {
    Saved(ClientPreferences),
    Conflict(ClientPreferences),
    ReadError(String),
    WriteFailed(String),
}

#[derive(Debug, Default)]
struct PrefsEventQueueState {
    items: VecDeque<GuiPrefsEvent>,
    closed: bool,
    waker: Option<Waker>,
}

/// Waker-driven queue delivering completed [`GuiPrefsEvent`] values to GPUI's UI loop.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrefsEventQueue {
    inner: Arc<Mutex<PrefsEventQueueState>>,
}

impl PrefsEventQueue {
    /// Enqueues an event and returns any registered [`Waker`] to invoke AFTER releasing worker
    /// locks and notifying the worker `Condvar`.
    fn push(&self, event: GuiPrefsEvent) -> Option<Waker> {
        match self.inner.lock() {
            Ok(mut state) if !state.closed => {
                state.items.push_back(event);
                state.waker.take()
            }
            _ => None,
        }
    }

    pub(crate) fn close(&self) {
        let waker = match self.inner.lock() {
            Ok(mut state) => {
                state.closed = true;
                state.waker.take()
            }
            Err(_) => None,
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) fn try_pop(&self) -> Option<GuiPrefsEvent> {
        self.inner.lock().ok()?.items.pop_front()
    }

    pub(crate) fn recv(&self) -> PrefsEventRecv {
        PrefsEventRecv {
            queue: self.clone(),
        }
    }
}

/// Future returned by [`PrefsEventQueue::recv`].
pub(crate) struct PrefsEventRecv {
    queue: PrefsEventQueue,
}

impl Future for PrefsEventRecv {
    type Output = Option<GuiPrefsEvent>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut state) = self.queue.inner.lock() else {
            return Poll::Ready(None);
        };
        if let Some(item) = state.items.pop_front() {
            return Poll::Ready(Some(item));
        }
        if state.closed {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerLifecycle {
    Running,
    Stopping,
    Exited,
}

struct WorkerQueue {
    generation: u64,
    clean_recovery_seq: u64,
    clean_save_seq: u64,
    latest_reload_id: u64,
    latest_user_edit_epoch: u64,
    last_saved_user_edit_epoch: u64,
    lifecycle: WorkerLifecycle,
    executing: Option<WorkerOpKind>,
    save_entered: bool,
    known_baseline: Option<ClientPreferences>,
    halted_for_error: bool,
    reload_replaces_unsaved: bool,
    last_reload_error: Option<(u64, String)>,
    next_task: Option<WorkerTask>,
    pending_reload_delta: Option<PendingReloadDelta>,
    last_completed_reload: Option<CompletedReload>,
    unresolved_save_outcome: Option<GuiPrefsFlushOutcome>,
}

impl WorkerQueue {
    const fn is_stopping(&self) -> bool {
        !matches!(self.lifecycle, WorkerLifecycle::Running)
    }

    const fn has_pending_save(&self) -> bool {
        matches!(self.executing, Some(WorkerOpKind::Save))
            || matches!(self.next_task, Some(WorkerTask::Save(_)))
    }

    const fn has_pending_persistence(&self) -> bool {
        self.has_pending_save()
            || ((self.pending_reload_delta.is_some() || self.reload_replaces_unsaved)
                && (matches!(self.executing, Some(WorkerOpKind::Reload(_)))
                    || matches!(self.next_task, Some(WorkerTask::Reload { .. }))))
    }

    const fn is_busy(&self) -> bool {
        self.executing.is_some() || self.next_task.is_some()
    }
}

#[cfg(test)]
struct TestReloadPause {
    target_reload_id: u64,
    entered_tx: std::sync::mpsc::Sender<()>,
    release_rx: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
struct TestPollPause {
    entered_tx: std::sync::mpsc::Sender<()>,
    release_rx: std::sync::mpsc::Receiver<()>,
}

struct GuiPrefsShared {
    state: Mutex<WorkerQueue>,
    cv: Condvar,
    #[cfg(test)]
    reload_pause: Mutex<Option<TestReloadPause>>,
    #[cfg(test)]
    poll_pause: Mutex<Option<TestPollPause>>,
}

/// Owned handle to the dedicated background FIFO OS worker thread for GUI client preferences.
pub(crate) struct GuiPrefsWorker {
    shared: Arc<GuiPrefsShared>,
    events: PrefsEventQueue,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for GuiPrefsWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuiPrefsWorker").finish_non_exhaustive()
    }
}

impl GuiPrefsWorker {
    pub(crate) fn spawn(
        generation: u64,
        initial_baseline: Option<ClientPreferences>,
    ) -> io::Result<(Self, PrefsEventQueue)> {
        let shared = Arc::new(GuiPrefsShared {
            state: Mutex::new(WorkerQueue {
                generation,
                clean_recovery_seq: 0,
                clean_save_seq: 0,
                latest_reload_id: 0,
                latest_user_edit_epoch: 0,
                last_saved_user_edit_epoch: 0,
                lifecycle: WorkerLifecycle::Running,
                executing: None,
                save_entered: false,
                known_baseline: initial_baseline,
                halted_for_error: initial_baseline.is_none(),
                reload_replaces_unsaved: false,
                last_reload_error: None,
                next_task: None,
                pending_reload_delta: None,
                last_completed_reload: None,
                unresolved_save_outcome: None,
            }),
            cv: Condvar::new(),
            #[cfg(test)]
            reload_pause: Mutex::new(None),
            #[cfg(test)]
            poll_pause: Mutex::new(None),
        });
        let events = PrefsEventQueue::default();
        let bg_shared = Arc::clone(&shared);
        let bg_events = events.clone();
        let handle = thread::Builder::new()
            .name(String::from("baro-gui-prefs-worker"))
            .spawn(move || run_worker_loop(&bg_shared, &bg_events))?;
        Ok((
            Self {
                shared,
                events: events.clone(),
                handle: Some(handle),
            },
            events,
        ))
    }

    pub(crate) fn reset_baseline(&self, generation: u64, baseline: Option<ClientPreferences>) {
        if let Ok(mut q) = self.shared.state.lock() {
            q.generation = generation;
            q.latest_reload_id = 0;
            q.latest_user_edit_epoch = 0;
            q.last_saved_user_edit_epoch = 0;
            q.known_baseline = baseline;
            q.halted_for_error = baseline.is_none();
            q.reload_replaces_unsaved = false;
            q.last_reload_error = None;
            q.next_task = None;
            q.pending_reload_delta = None;
            q.last_completed_reload = None;
            q.unresolved_save_outcome = None;
            self.shared.cv.notify_all();
        }
    }

    pub(crate) fn clean_recovery_seq(&self) -> u64 {
        self.shared.state.lock().map_or(0, |q| q.clean_recovery_seq)
    }

    #[cfg(test)]
    pub(crate) fn pause_reload_for_test(
        &self,
        target_reload_id: u64,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        if let Ok(mut slot) = self.shared.reload_pause.lock() {
            *slot = Some(TestReloadPause {
                target_reload_id,
                entered_tx,
                release_rx,
            });
        }
        (entered_rx, release_tx)
    }

    #[cfg(test)]
    pub(crate) fn pause_poll_for_test(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        if let Ok(mut slot) = self.shared.poll_pause.lock() {
            *slot = Some(TestPollPause {
                entered_tx,
                release_rx,
            });
        }
        (entered_rx, release_tx)
    }

    pub(crate) fn ack_polled_baseline(
        &self,
        generation: u64,
        baseline: Option<ClientPreferences>,
        halted_for_error: bool,
        recovered_conflict: Option<&str>,
    ) {
        if let Ok(mut q) = self.shared.state.lock()
            && q.generation == generation
            && !matches!(
                q.executing,
                Some(WorkerOpKind::Save | WorkerOpKind::Reload(_))
            )
            && !matches!(
                q.next_task,
                Some(WorkerTask::Save(_) | WorkerTask::Reload { .. })
            )
        {
            q.known_baseline = baseline;
            q.halted_for_error = halted_for_error;
            if let Some(msg) = recovered_conflict {
                q.last_reload_error = None;
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Conflict(msg.to_owned()));
            }
        }
    }

    pub(crate) fn submit_poll(
        &self,
        generation: u64,
        poll_invalidation_epoch: u64,
        target: ClientPreferencesTarget,
    ) {
        if let Ok(mut q) = self.shared.state.lock() {
            if q.is_stopping() || q.generation != generation || q.is_busy() {
                return;
            }
            q.next_task = Some(WorkerTask::Poll {
                generation,
                poll_invalidation_epoch,
                target,
            });
            self.shared.cv.notify_all();
        }
    }

    /// Submits a reload request on the serialized worker. When this reload supersedes an
    /// unacknowledged earlier reload, displaces a queued save, or leaves unresolved edits (with no
    /// newer clean `Saved` covering `req.user_edit_epoch`), returns `Some(current_clean_seq)` so
    /// the caller invalidates any superseded reload's `clean_recovery_seq` advance.
    pub(crate) fn submit_reload(&self, req: ReloadRequest) -> Option<u64> {
        let Ok(mut q) = self.shared.state.lock() else {
            return None;
        };
        if q.is_stopping() || q.generation != req.generation {
            return None;
        }
        q.latest_reload_id = req.reload_id;
        q.latest_user_edit_epoch = q.latest_user_edit_epoch.max(req.user_edit_epoch);
        let displaced_queued_save = matches!(q.next_task, Some(WorkerTask::Save(_)));
        let saved_resolved_fg = q.last_saved_user_edit_epoch >= req.user_edit_epoch
            && q.clean_save_seq > req.sync_error_worker_seq;
        let still_unresolved = displaced_queued_save
            || (!saved_resolved_fg && req.has_unresolved_edits)
            || q.unresolved_save_outcome.is_some()
            || q.pending_reload_delta
                .as_ref()
                .is_some_and(|delta| delta.dirty_mask.any());
        q.reload_replaces_unsaved = still_unresolved;
        q.pending_reload_delta = None;
        q.last_completed_reload = None;
        q.next_task = Some(WorkerTask::Reload {
            generation: req.generation,
            reload_id: req.reload_id,
            target: req.target,
        });
        let invalidated_seq = still_unresolved.then_some(q.clean_recovery_seq);
        self.shared.cv.notify_all();
        invalidated_seq
    }

    /// Records a field-level edit made while `reload_id` is queued, running, or just completed so
    /// the worker merges and saves it directly without needing a GPUI foreground round-trip.
    /// Returns `false` when the reload already failed or the worker is halted, recording an
    /// unresolved save failure inside the worker so immediate quit never reports `Clean`.
    pub(crate) fn record_reload_dirty(&self, generation: u64, delta: PendingReloadDelta) -> bool {
        if !delta.dirty_mask.any() {
            return true;
        }
        let Ok(mut q) = self.shared.state.lock() else {
            return false;
        };
        if q.is_stopping() || q.generation != generation {
            return false;
        }
        q.latest_user_edit_epoch = q.latest_user_edit_epoch.max(delta.user_edit_epoch);
        let reload_active = q.executing == Some(WorkerOpKind::Reload(delta.reload_id))
            || matches!(
                &q.next_task,
                Some(WorkerTask::Reload { reload_id, .. }) if *reload_id == delta.reload_id
            );
        if reload_active {
            if let Some(prev) = &mut q.pending_reload_delta
                && prev.reload_id == delta.reload_id
            {
                prev.user_edit_epoch = delta.user_edit_epoch;
                prev.dirty_mask = prev.dirty_mask.union(delta.dirty_mask);
                prev.prefs = delta.prefs;
                prev.cli_overrides = delta.cli_overrides;
                prev.success_notice = delta.success_notice;
            } else {
                q.pending_reload_delta = Some(delta);
            }
            self.shared.cv.notify_all();
            return true;
        }
        if q.halted_for_error && q.executing != Some(WorkerOpKind::Save) {
            if let Some((_, err)) = q
                .last_reload_error
                .as_ref()
                .filter(|(id, _)| *id == delta.reload_id)
            {
                // Unconditionally replace any obsolete Conflict/prior outcome with the failure
                // from the edited reload_id so late edits match in-flight edit behavior.
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(err.clone()));
            } else if q.unresolved_save_outcome.is_none() {
                let err = q.last_reload_error.as_ref().map_or_else(
                    || {
                        String::from(
                            "Preferences file is unreadable. Repair or move it aside, then Reload.",
                        )
                    },
                    |(_, msg)| msg.clone(),
                );
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(err));
            }
            self.shared.cv.notify_all();
            return false;
        }
        let req = if let Some(completed) = &mut q.last_completed_reload
            && completed.reload_id == delta.reload_id
        {
            completed.delta.user_edit_epoch = delta.user_edit_epoch;
            completed.delta.dirty_mask = completed.delta.dirty_mask.union(delta.dirty_mask);
            completed.delta.prefs = delta.prefs;
            completed.delta.cli_overrides = delta.cli_overrides;
            completed.delta.success_notice = delta.success_notice;
            let merged = merge_reload_delta(completed.latest, &completed.delta);
            Some(PendingSaveRequest {
                generation,
                user_edit_epoch: completed.delta.user_edit_epoch,
                target: completed.target.clone(),
                reviewed_baseline: None,
                prefs: merged,
                cli_overrides: completed.delta.cli_overrides,
                success_notice: completed.delta.success_notice.clone(),
            })
        } else {
            None
        };
        if let Some(req) = req {
            let queued = enqueue_or_coalesce_save(&mut q, req);
            self.shared.cv.notify_all();
            return queued;
        }
        false
    }

    pub(crate) fn submit_save(&self, req: PendingSaveRequest) -> bool {
        let Ok(mut q) = self.shared.state.lock() else {
            return false;
        };
        if q.is_stopping() || q.generation != req.generation {
            return false;
        }
        if req.reviewed_baseline.is_some() {
            if q.known_baseline != req.reviewed_baseline
                || matches!(q.next_task, Some(WorkerTask::Reload { .. }))
            {
                return false;
            }
            q.latest_user_edit_epoch = q.latest_user_edit_epoch.max(req.user_edit_epoch);
            q.halted_for_error = false;
            q.next_task = Some(WorkerTask::Save(req));
            self.shared.cv.notify_all();
            return true;
        }
        q.latest_user_edit_epoch = q.latest_user_edit_epoch.max(req.user_edit_epoch);
        if q.halted_for_error && q.executing != Some(WorkerOpKind::Save) {
            if q.unresolved_save_outcome.is_none() {
                let err = q.last_reload_error.as_ref().map_or_else(
                    || {
                        String::from(
                            "Preferences file is unreadable. Repair or move it aside, then Reload.",
                        )
                    },
                    |(_, msg)| msg.clone(),
                );
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(err));
            }
            self.shared.cv.notify_all();
            return false;
        }
        let queued = enqueue_or_coalesce_save(&mut q, req);
        self.shared.cv.notify_all();
        queued
    }

    pub(crate) fn is_save_in_flight(&self) -> bool {
        self.shared
            .state
            .lock()
            .is_ok_and(|q| q.executing == Some(WorkerOpKind::Save))
    }

    pub(crate) fn has_pending_save(&self) -> bool {
        self.shared
            .state
            .lock()
            .is_ok_and(|q| q.has_pending_persistence())
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.shared.state.lock().is_ok_and(|q| q.is_busy())
    }

    /// Blocks on the worker's `Condvar` until no preferences save or dirty reload-merge is
    /// executing or queued, up to `timeout` (zero GPUI foreground executor dependency), returning
    /// any unresolved conflict, failure, or timeout alongside the worker's monotonic
    /// `clean_recovery_seq`.
    pub(crate) fn flush_blocking_with_seq(&self, timeout: Duration) -> (GuiPrefsFlushOutcome, u64) {
        if !self.wait_cond(timeout, |q| !q.has_pending_persistence()) {
            return (GuiPrefsFlushOutcome::TimedOut, self.clean_recovery_seq());
        }
        self.shared
            .state
            .lock()
            .ok()
            .map_or((GuiPrefsFlushOutcome::Clean, 0), |q| {
                (
                    q.unresolved_save_outcome
                        .clone()
                        .unwrap_or(GuiPrefsFlushOutcome::Clean),
                    q.clean_recovery_seq,
                )
            })
    }

    #[cfg(test)]
    pub(crate) fn flush_blocking(&self, timeout: Duration) -> GuiPrefsFlushOutcome {
        self.flush_blocking_with_seq(timeout).0
    }

    /// Blocks until the worker has no executing or queued task of any kind, up to `timeout`.
    pub(crate) fn wait_idle_blocking(&self, timeout: Duration) -> bool {
        self.wait_cond(timeout, |q| !q.is_busy())
    }

    /// Blocks until the worker has entered an active disk save attempt, up to `timeout`.
    pub(crate) fn wait_until_save_entered(&self, timeout: Duration) -> bool {
        self.wait_cond(timeout, |q| q.save_entered)
    }

    fn wait_cond(&self, timeout: Duration, predicate: impl Fn(&WorkerQueue) -> bool) -> bool {
        let Ok(mut q) = self.shared.state.lock() else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        while !predicate(&q) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let Ok((guard, _)) = self.shared.cv.wait_timeout(q, remaining) else {
                return false;
            };
            q = guard;
        }
        true
    }
}

impl Drop for GuiPrefsWorker {
    fn drop(&mut self) {
        self.events.close();
        if let Ok(mut q) = self.shared.state.lock() {
            if q.lifecycle == WorkerLifecycle::Running {
                q.lifecycle = WorkerLifecycle::Stopping;
            }
            q.next_task = None;
            self.shared.cv.notify_all();
        }
        if self.wait_cond(Duration::from_millis(500), |q| {
            q.lifecycle == WorkerLifecycle::Exited
        }) && let Some(handle) = self.handle.take()
        {
            let _ = handle.join();
        }
    }
}

fn run_worker_loop(shared: &GuiPrefsShared, events: &PrefsEventQueue) {
    loop {
        let task = {
            let Ok(mut q) = shared.state.lock() else {
                return;
            };
            while !q.is_stopping() && q.next_task.is_none() {
                let Ok(guard) = shared.cv.wait(q) else {
                    return;
                };
                q = guard;
            }
            if q.is_stopping() && q.next_task.is_none() {
                q.lifecycle = WorkerLifecycle::Exited;
                shared.cv.notify_all();
                return;
            }
            let Some(task) = q.next_task.take() else {
                continue;
            };
            match &task {
                WorkerTask::Poll { .. } => q.executing = Some(WorkerOpKind::Poll),
                WorkerTask::Reload { reload_id, .. } => {
                    q.executing = Some(WorkerOpKind::Reload(*reload_id));
                }
                WorkerTask::Save(_) => q.executing = Some(WorkerOpKind::Save),
            }
            task
        };

        match task {
            WorkerTask::Poll {
                generation,
                poll_invalidation_epoch,
                target,
            } => {
                execute_poll(shared, events, generation, poll_invalidation_epoch, &target);
            }
            WorkerTask::Reload {
                generation,
                reload_id,
                target,
            } => {
                execute_reload(shared, events, generation, reload_id, &target);
            }
            WorkerTask::Save(req) => {
                execute_save(shared, events, req);
            }
        }
    }
}

fn execute_poll(
    shared: &GuiPrefsShared,
    events: &PrefsEventQueue,
    generation: u64,
    poll_invalidation_epoch: u64,
    target: &ClientPreferencesTarget,
) {
    #[cfg(test)]
    {
        let pause = shared
            .poll_pause
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(pause) = pause {
            let _ = pause.entered_tx.send(());
            let _ = pause.release_rx.recv_timeout(Duration::from_secs(5));
        }
    }
    let result = load_client_preferences_for(target).map_err(|err| err.to_string());
    let waker = {
        let Ok(mut q) = shared.state.lock() else {
            return;
        };
        q.executing = None;
        if q.generation != generation {
            shared.cv.notify_all();
            return;
        }
        let save_queued = matches!(q.next_task, Some(WorkerTask::Save(_)));
        let waker = match result {
            Ok(latest) => {
                if save_queued {
                    if q.known_baseline == Some(latest) && !q.halted_for_error {
                        // Disk unchanged while edit queued behind poll: let queued save run immediately.
                        None
                    } else {
                        q.known_baseline = Some(latest);
                        q.halted_for_error = true;
                        q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Conflict(
                            String::from("preferences.json changed in another client"),
                        ));
                        drop_queued_non_matching_saves(&mut q, Some(latest));
                        events.push(GuiPrefsEvent::Conflict {
                            generation,
                            clean_seq: q.clean_recovery_seq,
                            latest,
                        })
                    }
                } else {
                    // Keep q.known_baseline until the UI acknowledges this poll at the same
                    // poll_invalidation_epoch, so a local edit raced ahead of event delivery never
                    // rebases silently onto external disk.
                    events.push(GuiPrefsEvent::Polled {
                        generation,
                        poll_invalidation_epoch,
                        result: Ok(latest),
                    })
                }
            }
            Err(err) => {
                if save_queued {
                    q.known_baseline = None;
                    q.halted_for_error = true;
                    q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(err.clone()));
                    drop_queued_saves(&mut q);
                    events.push(GuiPrefsEvent::ReadError {
                        generation,
                        clean_seq: q.clean_recovery_seq,
                        message: err,
                    })
                } else {
                    events.push(GuiPrefsEvent::Polled {
                        generation,
                        poll_invalidation_epoch,
                        result: Err(err),
                    })
                }
            }
        };
        shared.cv.notify_all();
        waker
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn execute_reload(
    shared: &GuiPrefsShared,
    events: &PrefsEventQueue,
    generation: u64,
    reload_id: u64,
    target: &ClientPreferencesTarget,
) {
    #[cfg(test)]
    {
        let pause = shared.reload_pause.lock().ok().and_then(|mut slot| {
            if slot
                .as_ref()
                .is_some_and(|p| p.target_reload_id == reload_id)
            {
                slot.take()
            } else {
                None
            }
        });
        if let Some(pause) = pause {
            let _ = pause.entered_tx.send(());
            let _ = pause.release_rx.recv_timeout(Duration::from_secs(5));
        }
    }
    let result = load_client_preferences_for(target).map_err(|err| err.to_string());
    let waker = {
        let Ok(mut q) = shared.state.lock() else {
            return;
        };
        q.executing = None;
        if q.generation != generation {
            shared.cv.notify_all();
            return;
        }
        // Only consume pending_reload_delta when it belongs to THIS reload_id so an executing
        // Reload A never drops a dirty delta recorded for a newer queued Reload B.
        let matching_delta = if q
            .pending_reload_delta
            .as_ref()
            .is_some_and(|delta| delta.reload_id == reload_id && delta.dirty_mask.any())
        {
            q.pending_reload_delta.take()
        } else {
            None
        };
        let newer_reload_queued = matches!(q.next_task, Some(WorkerTask::Reload { .. }));
        let is_current_reload = !newer_reload_queued && q.latest_reload_id == reload_id;
        match &result {
            Ok(latest) => {
                q.known_baseline = Some(*latest);
                q.halted_for_error = false;
                q.last_reload_error = None;
                if let Some(delta) = matching_delta {
                    let merged = merge_reload_delta(*latest, &delta);
                    let req = PendingSaveRequest {
                        generation,
                        user_edit_epoch: delta.user_edit_epoch,
                        target: target.clone(),
                        reviewed_baseline: None,
                        prefs: merged,
                        cli_overrides: delta.cli_overrides,
                        success_notice: delta.success_notice.clone(),
                    };
                    q.last_completed_reload = Some(CompletedReload {
                        reload_id,
                        target: target.clone(),
                        latest: *latest,
                        delta,
                    });
                    let _ = enqueue_or_coalesce_save(&mut q, req);
                } else if is_current_reload {
                    q.unresolved_save_outcome = None;
                    q.reload_replaces_unsaved = false;
                    q.clean_recovery_seq = q.clean_recovery_seq.wrapping_add(1);
                    q.last_completed_reload = Some(CompletedReload {
                        reload_id,
                        target: target.clone(),
                        latest: *latest,
                        delta: PendingReloadDelta::empty(reload_id),
                    });
                }
            }
            Err(err) => {
                q.known_baseline = None;
                q.halted_for_error = true;
                q.last_reload_error = Some((reload_id, err.clone()));
                q.last_completed_reload = None;
                if matching_delta.is_some() || (is_current_reload && q.reload_replaces_unsaved) {
                    q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(err.clone()));
                }
                drop_queued_saves(&mut q);
            }
        }
        let waker = events.push(GuiPrefsEvent::Reloaded {
            generation,
            reload_id,
            clean_seq: q.clean_recovery_seq,
            result,
        });
        shared.cv.notify_all();
        waker
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn prepare_save_expected(
    shared: &GuiPrefsShared,
    events: &PrefsEventQueue,
    req: &PendingSaveRequest,
) -> Option<ClientPreferences> {
    let mut q = shared.state.lock().ok()?;
    if q.generation != req.generation {
        q.executing = None;
        shared.cv.notify_all();
        return None;
    }
    if let Some(reviewed) = req.reviewed_baseline {
        if q.known_baseline != Some(reviewed) {
            q.executing = None;
            shared.cv.notify_all();
            return None;
        }
    } else if q.halted_for_error {
        q.executing = None;
        shared.cv.notify_all();
        return None;
    }
    let Some(expected) = req.reviewed_baseline.or(q.known_baseline) else {
        let message =
            String::from("Preferences file is unreadable. Repair or move it aside, then Reload.");
        q.halted_for_error = true;
        q.executing = None;
        q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(message.clone()));
        drop_queued_saves(&mut q);
        let waker = events.push(GuiPrefsEvent::ReadError {
            generation: req.generation,
            clean_seq: q.clean_recovery_seq,
            message,
        });
        shared.cv.notify_all();
        drop(q);
        if let Some(waker) = waker {
            waker.wake();
        }
        return None;
    };
    q.save_entered = true;
    shared.cv.notify_all();
    Some(expected)
}

fn execute_save(shared: &GuiPrefsShared, events: &PrefsEventQueue, req: PendingSaveRequest) {
    let Some(expected) = prepare_save_expected(shared, events, &req) else {
        return;
    };

    let updated = req
        .cli_overrides
        .mask_for_save(req.prefs.apply_to_client_preferences(expected), expected);
    let outcome = perform_atomic_save(&req.target, expected, updated);

    let waker = {
        let Ok(mut q) = shared.state.lock() else {
            return;
        };
        q.save_entered = false;
        q.executing = None;
        if q.generation != req.generation {
            shared.cv.notify_all();
            return;
        }
        let waker = match outcome {
            SaveAttemptOutcome::Saved(saved) => {
                q.known_baseline = Some(saved);
                q.halted_for_error = false;
                q.last_reload_error = None;
                q.unresolved_save_outcome = None;
                q.last_saved_user_edit_epoch =
                    q.last_saved_user_edit_epoch.max(req.user_edit_epoch);
                if req.user_edit_epoch == q.latest_user_edit_epoch {
                    q.reload_replaces_unsaved = false;
                    q.clean_recovery_seq = q.clean_recovery_seq.wrapping_add(1);
                    q.clean_save_seq = q.clean_recovery_seq;
                }
                events.push(GuiPrefsEvent::Saved {
                    generation: req.generation,
                    user_edit_epoch: req.user_edit_epoch,
                    saved,
                    success_notice: req.success_notice,
                })
            }
            SaveAttemptOutcome::Conflict(latest) => {
                q.known_baseline = Some(latest);
                q.halted_for_error = true;
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Conflict(String::from(
                    "preferences.json changed in another client",
                )));
                // Always discard any queued Save (including duplicate explicit overwrites) so an
                // unreviewed competing update on disk can never be silently overwritten.
                drop_queued_saves(&mut q);
                events.push(GuiPrefsEvent::Conflict {
                    generation: req.generation,
                    clean_seq: q.clean_recovery_seq,
                    latest,
                })
            }
            SaveAttemptOutcome::ReadError(message) => {
                q.known_baseline = None;
                q.halted_for_error = true;
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(message.clone()));
                drop_queued_saves(&mut q);
                events.push(GuiPrefsEvent::ReadError {
                    generation: req.generation,
                    clean_seq: q.clean_recovery_seq,
                    message,
                })
            }
            SaveAttemptOutcome::WriteFailed(message) => {
                q.halted_for_error = true;
                q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Failed(message.clone()));
                drop_queued_saves(&mut q);
                events.push(GuiPrefsEvent::WriteFailed {
                    generation: req.generation,
                    clean_seq: q.clean_recovery_seq,
                    message,
                })
            }
        };
        shared.cv.notify_all();
        waker
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn enqueue_or_coalesce_save(q: &mut WorkerQueue, req: PendingSaveRequest) -> bool {
    match &mut q.next_task {
        Some(WorkerTask::Reload { .. }) => false,
        Some(WorkerTask::Save(prev)) => {
            prev.user_edit_epoch = req.user_edit_epoch;
            prev.prefs = req.prefs;
            prev.cli_overrides = req.cli_overrides;
            // Always replace notice unconditionally so a follow-up edit clears a queued reset notice.
            prev.success_notice = req.success_notice;
            true
        }
        _ => {
            q.next_task = Some(WorkerTask::Save(req));
            true
        }
    }
}

fn merge_reload_delta(latest: ClientPreferences, delta: &PendingReloadDelta) -> Personalization {
    let base = delta
        .cli_overrides
        .preserve_over_external(Personalization::from(latest), delta.prefs);
    delta.dirty_mask.merge_dirty(base, delta.prefs)
}

fn drop_queued_saves(q: &mut WorkerQueue) {
    if matches!(q.next_task, Some(WorkerTask::Save(_))) {
        q.next_task = None;
    }
}

fn drop_queued_non_matching_saves(q: &mut WorkerQueue, baseline: Option<ClientPreferences>) {
    if let Some(WorkerTask::Save(req)) = &q.next_task
        && (req.reviewed_baseline.is_none() || req.reviewed_baseline != baseline)
    {
        q.next_task = None;
    }
}

fn perform_atomic_save(
    target: &ClientPreferencesTarget,
    expected: ClientPreferences,
    updated: ClientPreferences,
) -> SaveAttemptOutcome {
    match save_client_preferences_for(target, &expected, &updated) {
        Ok(saved) => SaveAttemptOutcome::Saved(saved),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            match load_client_preferences_for(target) {
                Ok(latest) => SaveAttemptOutcome::Conflict(latest),
                Err(reload_err) => SaveAttemptOutcome::ReadError(reload_err.to_string()),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::InvalidData => SaveAttemptOutcome::ReadError(
            format!("Couldn't save preferences: {err}. Changes apply only to this session."),
        ),
        Err(err) => SaveAttemptOutcome::WriteFailed(format!(
            "Couldn't save preferences: {err}. Changes apply only to this session."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personalize::{AppearanceChoice, MotionStyle};
    use barod::preferences::save_client_preferences_at;

    #[test]
    fn coalescing_follow_up_edit_clears_stale_reset_notice() -> io::Result<()> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-prefs-coalesce-notice-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        let lock_path = dir.join("preferences.json.lock");
        let initial = ClientPreferences::default();
        save_client_preferences_at(&path, None, &initial, &initial)?;
        let target = ClientPreferencesTarget::canonical(path.clone(), None);

        let (worker, events) = GuiPrefsWorker::spawn(1, Some(initial))?;

        // Hold writer lock so Save 1 blocks while Reset + ordinary edit coalesce in next_task.
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock()?;

        let mut prefs1 = Personalization::from(initial);
        prefs1.motion = MotionStyle::Off;
        assert!(worker.submit_save(PendingSaveRequest {
            generation: 1,
            user_edit_epoch: 1,
            target: target.clone(),
            reviewed_baseline: None,
            prefs: prefs1,
            cli_overrides: CliPreferenceOverrides::default(),
            success_notice: None,
        }));
        assert!(worker.wait_until_save_entered(Duration::from_secs(2)));

        // Queue Reset with confirmation notice, then follow-up edit with None notice.
        assert!(worker.submit_save(PendingSaveRequest {
            generation: 1,
            user_edit_epoch: 2,
            target: target.clone(),
            reviewed_baseline: None,
            prefs: Personalization::default(),
            cli_overrides: CliPreferenceOverrides::default(),
            success_notice: Some(String::from("Reset defaults.")),
        }));
        let prefs2 = Personalization {
            appearance: AppearanceChoice::Light,
            ..Personalization::default()
        };
        assert!(worker.submit_save(PendingSaveRequest {
            generation: 1,
            user_edit_epoch: 3,
            target,
            reviewed_baseline: None,
            prefs: prefs2,
            cli_overrides: CliPreferenceOverrides::default(),
            success_notice: None,
        }));

        drop(lock_file);
        assert_eq!(
            worker.flush_blocking(Duration::from_secs(2)),
            GuiPrefsFlushOutcome::Clean
        );
        assert!(worker.wait_idle_blocking(Duration::from_secs(2)));

        let mut notices = Vec::new();
        while let Some(ev) = events.try_pop() {
            if let GuiPrefsEvent::Saved { success_notice, .. } = ev {
                notices.push(success_notice);
            }
        }
        assert_eq!(
            notices,
            vec![None, None],
            "follow-up edit coalesced over queued reset must clear stale reset confirmation notice"
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn overlapping_reload_preserves_newer_reloads_dirty_delta() -> io::Result<()> {
        use baro_core::preferences::TerminalColors;
        use barod::preferences::load_client_preferences_at;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-overlap-reload-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        let initial = ClientPreferences::default();
        let external = ClientPreferences {
            motion: MotionStyle::Off,
            terminal_colors: TerminalColors::Dark,
            ..initial
        };
        save_client_preferences_at(&path, None, &initial, &external)?;
        let target = ClientPreferencesTarget::canonical(path.clone(), None);

        let (worker, _events) = GuiPrefsWorker::spawn(1, Some(initial))?;

        // Pause Reload A (reload_id = 1) while Reload B (reload_id = 2) and B's dirty edit queue.
        let (entered_rx, release_tx) = worker.pause_reload_for_test(1);
        let _ = worker.submit_reload(ReloadRequest {
            generation: 1,
            reload_id: 1,
            user_edit_epoch: 0,
            target: target.clone(),
            has_unresolved_edits: false,
            sync_error_worker_seq: 0,
        });
        assert!(
            entered_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "Reload A must be executing before queueing Reload B"
        );

        let _ = worker.submit_reload(ReloadRequest {
            generation: 1,
            reload_id: 2,
            user_edit_epoch: 0,
            target,
            has_unresolved_edits: false,
            sync_error_worker_seq: 0,
        });
        let edited = Personalization {
            appearance: AppearanceChoice::Light,
            ..Personalization::default()
        };
        worker.record_reload_dirty(
            1,
            PendingReloadDelta {
                reload_id: 2,
                user_edit_epoch: 1,
                dirty_mask: PersonalizationMask::APPEARANCE,
                prefs: edited,
                cli_overrides: CliPreferenceOverrides::default(),
                success_notice: None,
            },
        );

        // Release Reload A: it must NOT consume Reload B's delta; Reload B must finish and persist
        // Appearance = Light merged onto external (motion = Off, terminal_colors = Dark).
        let _ = release_tx.send(());
        assert_eq!(
            worker.flush_blocking(Duration::from_secs(2)),
            GuiPrefsFlushOutcome::Clean
        );
        let saved = load_client_preferences_at(&path, None)?;
        assert_eq!(saved.appearance, AppearanceChoice::Light);
        assert_eq!(saved.motion, MotionStyle::Off);
        assert_eq!(saved.terminal_colors, TerminalColors::Dark);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn late_edit_after_failed_reload_replaces_stale_conflict_outcome() -> io::Result<()> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-late-conflict-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        std::fs::write(&path, "{broken-json")?;
        let target = ClientPreferencesTarget::canonical(path, None);

        let (worker, _events) = GuiPrefsWorker::spawn(1, Some(ClientPreferences::default()))?;
        if let Ok(mut q) = worker.shared.state.lock() {
            q.unresolved_save_outcome = Some(GuiPrefsFlushOutcome::Conflict(String::from(
                "stale conflict",
            )));
            q.halted_for_error = true;
            q.last_reload_error = Some((7, String::from("malformed preferences.json")));
        }
        assert!(!worker.record_reload_dirty(
            1,
            PendingReloadDelta {
                reload_id: 7,
                user_edit_epoch: 1,
                dirty_mask: PersonalizationMask::APPEARANCE,
                prefs: Personalization {
                    appearance: AppearanceChoice::Dark,
                    ..Personalization::default()
                },
                cli_overrides: CliPreferenceOverrides::default(),
                success_notice: None,
            },
        ));
        assert_eq!(
            worker.flush_blocking(Duration::from_secs(1)),
            GuiPrefsFlushOutcome::Failed(String::from("malformed preferences.json"))
        );

        drop(target);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn flush_blocking_waits_for_in_flight_replacement_reload_and_returns_failed() -> io::Result<()>
    {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-inflight-replace-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        std::fs::write(&path, "{broken-json")?;
        let target = ClientPreferencesTarget::canonical(path, None);

        let (worker, _events) = GuiPrefsWorker::spawn(1, None)?;
        let (entered_rx, release_tx) = worker.pause_reload_for_test(2);

        // Submit replacement Reload B while foreground has unresolved unsaved edits; pause it.
        let _ = worker.submit_reload(ReloadRequest {
            generation: 1,
            reload_id: 2,
            user_edit_epoch: 1,
            target,
            has_unresolved_edits: true,
            sync_error_worker_seq: 0,
        });
        assert!(
            entered_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "Reload B must enter execution before flush_blocking runs"
        );

        // Deterministically prove flush_blocking sees pending persistence while Reload B is paused.
        assert_eq!(
            worker.flush_blocking(Duration::ZERO),
            GuiPrefsFlushOutcome::TimedOut,
            "flush_blocking(ZERO) must time out while replacement Reload B is paused in flight"
        );

        let _ = release_tx.send(());
        let outcome = worker.flush_blocking(Duration::from_secs(2));
        assert!(
            matches!(outcome, GuiPrefsFlushOutcome::Failed(_)),
            "flush_blocking must return Failed once paused malformed Reload B completes, got {outcome:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
