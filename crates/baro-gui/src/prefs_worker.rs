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

use crate::personalize::{CliPreferenceOverrides, Personalization};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerOpKind {
    Poll,
    Reload,
    Save,
}

/// Request queued for the dedicated preferences worker to persist desktop/shared edits.
#[derive(Debug, Clone)]
pub(crate) struct PendingSaveRequest {
    pub generation: u64,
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
        edit_epoch: u64,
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
        edit_epoch: u64,
        result: Result<ClientPreferences, String>,
    },
    Reloaded {
        generation: u64,
        reload_id: u64,
        result: Result<ClientPreferences, String>,
    },
    Saved {
        generation: u64,
        saved: ClientPreferences,
        success_notice: Option<String>,
    },
    Conflict {
        generation: u64,
        latest: ClientPreferences,
    },
    ReadError {
        generation: u64,
        message: String,
    },
    WriteFailed {
        generation: u64,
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
    lifecycle: WorkerLifecycle,
    executing: Option<WorkerOpKind>,
    save_entered: bool,
    known_baseline: Option<ClientPreferences>,
    halted_for_error: bool,
    next_task: Option<WorkerTask>,
}

impl WorkerQueue {
    const fn is_stopping(&self) -> bool {
        !matches!(self.lifecycle, WorkerLifecycle::Running)
    }

    const fn has_pending_save(&self) -> bool {
        matches!(self.executing, Some(WorkerOpKind::Save))
            || matches!(self.next_task, Some(WorkerTask::Save(_)))
    }

    const fn is_busy(&self) -> bool {
        self.executing.is_some() || self.next_task.is_some()
    }
}

struct GuiPrefsShared {
    state: Mutex<WorkerQueue>,
    cv: Condvar,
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
                lifecycle: WorkerLifecycle::Running,
                executing: None,
                save_entered: false,
                known_baseline: initial_baseline,
                halted_for_error: initial_baseline.is_none(),
                next_task: None,
            }),
            cv: Condvar::new(),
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
            q.known_baseline = baseline;
            q.halted_for_error = baseline.is_none();
            q.next_task = None;
            self.shared.cv.notify_all();
        }
    }

    pub(crate) fn ack_polled_baseline(
        &self,
        generation: u64,
        baseline: Option<ClientPreferences>,
        halted_for_error: bool,
    ) {
        if let Ok(mut q) = self.shared.state.lock()
            && q.generation == generation
            && !q.is_busy()
        {
            q.known_baseline = baseline;
            q.halted_for_error = halted_for_error;
        }
    }

    pub(crate) fn submit_poll(
        &self,
        generation: u64,
        edit_epoch: u64,
        target: ClientPreferencesTarget,
    ) {
        if let Ok(mut q) = self.shared.state.lock() {
            if q.is_stopping() || q.generation != generation || q.is_busy() {
                return;
            }
            q.next_task = Some(WorkerTask::Poll {
                generation,
                edit_epoch,
                target,
            });
            self.shared.cv.notify_all();
        }
    }

    pub(crate) fn submit_reload(
        &self,
        generation: u64,
        reload_id: u64,
        target: ClientPreferencesTarget,
    ) {
        if let Ok(mut q) = self.shared.state.lock() {
            if q.is_stopping() || q.generation != generation {
                return;
            }
            q.next_task = Some(WorkerTask::Reload {
                generation,
                reload_id,
                target,
            });
            self.shared.cv.notify_all();
        }
    }

    pub(crate) fn submit_save(&self, req: PendingSaveRequest) {
        if let Ok(mut q) = self.shared.state.lock() {
            if q.is_stopping() || q.generation != req.generation {
                return;
            }
            if req.reviewed_baseline.is_some() {
                if q.known_baseline != req.reviewed_baseline
                    || matches!(q.next_task, Some(WorkerTask::Reload { .. }))
                {
                    return;
                }
                q.halted_for_error = false;
                q.next_task = Some(WorkerTask::Save(req));
            } else {
                if q.halted_for_error && q.executing != Some(WorkerOpKind::Save) {
                    return;
                }
                match &mut q.next_task {
                    Some(WorkerTask::Reload { .. }) => {}
                    Some(WorkerTask::Save(prev)) => {
                        prev.prefs = req.prefs;
                        prev.cli_overrides = req.cli_overrides;
                        if req.success_notice.is_some() {
                            prev.success_notice = req.success_notice;
                        }
                    }
                    _ => {
                        q.next_task = Some(WorkerTask::Save(req));
                    }
                }
            }
            self.shared.cv.notify_all();
        }
    }

    pub(crate) fn is_save_in_flight(&self) -> bool {
        self.shared
            .state
            .lock()
            .is_ok_and(|q| q.executing == Some(WorkerOpKind::Save))
    }

    pub(crate) fn has_pending_save(&self) -> bool {
        self.shared.state.lock().is_ok_and(|q| q.has_pending_save())
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.shared.state.lock().is_ok_and(|q| q.is_busy())
    }

    /// Blocks on the worker's `Condvar` until no preferences save is executing or queued,
    /// up to `timeout` (zero GPUI foreground executor dependency).
    pub(crate) fn flush_blocking(&self, timeout: Duration) -> bool {
        self.wait_cond(timeout, |q| !q.has_pending_save())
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
                WorkerTask::Reload { .. } => q.executing = Some(WorkerOpKind::Reload),
                WorkerTask::Save(_) => q.executing = Some(WorkerOpKind::Save),
            }
            task
        };

        match task {
            WorkerTask::Poll {
                generation,
                edit_epoch,
                target,
            } => {
                execute_poll(shared, events, generation, edit_epoch, &target);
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
    edit_epoch: u64,
    target: &ClientPreferencesTarget,
) {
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
                        drop_queued_non_matching_saves(&mut q, Some(latest));
                        events.push(GuiPrefsEvent::Conflict { generation, latest })
                    }
                } else {
                    // Keep q.known_baseline until the UI acknowledges this poll at the same edit_epoch,
                    // so a local edit raced ahead of event delivery never rebases silently onto external disk.
                    events.push(GuiPrefsEvent::Polled {
                        generation,
                        edit_epoch,
                        result: Ok(latest),
                    })
                }
            }
            Err(err) => {
                if save_queued {
                    q.known_baseline = None;
                    q.halted_for_error = true;
                    drop_queued_saves(&mut q);
                    events.push(GuiPrefsEvent::ReadError {
                        generation,
                        message: err,
                    })
                } else {
                    events.push(GuiPrefsEvent::Polled {
                        generation,
                        edit_epoch,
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
        if let Ok(latest) = &result {
            q.known_baseline = Some(*latest);
            q.halted_for_error = false;
        } else {
            q.known_baseline = None;
            q.halted_for_error = true;
            drop_queued_saves(&mut q);
        }
        let waker = events.push(GuiPrefsEvent::Reloaded {
            generation,
            reload_id,
            result,
        });
        shared.cv.notify_all();
        waker
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn execute_save(shared: &GuiPrefsShared, events: &PrefsEventQueue, req: PendingSaveRequest) {
    let expected = {
        let Ok(mut q) = shared.state.lock() else {
            return;
        };
        if q.generation != req.generation {
            q.executing = None;
            shared.cv.notify_all();
            return;
        }
        if let Some(reviewed) = req.reviewed_baseline {
            if q.known_baseline != Some(reviewed) {
                q.executing = None;
                shared.cv.notify_all();
                return;
            }
        } else if q.halted_for_error {
            q.executing = None;
            shared.cv.notify_all();
            return;
        }
        let Some(expected) = req.reviewed_baseline.or(q.known_baseline) else {
            q.halted_for_error = true;
            q.executing = None;
            drop_queued_saves(&mut q);
            let waker = events.push(GuiPrefsEvent::ReadError {
                generation: req.generation,
                message: String::from(
                    "Preferences file is unreadable. Repair or move it aside, then Reload.",
                ),
            });
            shared.cv.notify_all();
            drop(q);
            if let Some(waker) = waker {
                waker.wake();
            }
            return;
        };
        q.save_entered = true;
        shared.cv.notify_all();
        expected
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
                events.push(GuiPrefsEvent::Saved {
                    generation: req.generation,
                    saved,
                    success_notice: req.success_notice,
                })
            }
            SaveAttemptOutcome::Conflict(latest) => {
                q.known_baseline = Some(latest);
                q.halted_for_error = true;
                // Always discard any queued Save (including duplicate explicit overwrites) so an
                // unreviewed competing update on disk can never be silently overwritten.
                drop_queued_saves(&mut q);
                events.push(GuiPrefsEvent::Conflict {
                    generation: req.generation,
                    latest,
                })
            }
            SaveAttemptOutcome::ReadError(message) => {
                q.known_baseline = None;
                q.halted_for_error = true;
                drop_queued_saves(&mut q);
                events.push(GuiPrefsEvent::ReadError {
                    generation: req.generation,
                    message,
                })
            }
            SaveAttemptOutcome::WriteFailed(message) => {
                q.halted_for_error = true;
                drop_queued_saves(&mut q);
                events.push(GuiPrefsEvent::WriteFailed {
                    generation: req.generation,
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
