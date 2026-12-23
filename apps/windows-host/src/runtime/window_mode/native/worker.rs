use super::{Action, Observation, inspect};
use anyhow::{Context, Result, anyhow, ensure};
use anyremote_session::WindowMode;
use anyremote_windows_control::TrackedWindow;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub(crate) enum Completion {
    /// Cancellation won before entry. No native write was made.
    Cancelled,
    /// Preparation/authority failed before entry. No native write was made.
    Rejected(anyhow::Error),
    /// The synchronous native call returned. `Ok` is not mode confirmation;
    /// ShowWindow's native return is only the preceding visibility. Missing
    /// observation leaves the actor responsible for bounded read-only observation.
    Finished {
        result: Result<()>,
        observation: Option<Box<Observation>>,
    },
}

struct Control {
    phase: AtomicU8,
    observed: AtomicBool,
    completed: AtomicBool,
}
impl Control {
    fn new() -> Self {
        Self {
            phase: AtomicU8::new(QUEUED),
            observed: AtomicBool::new(true),
            completed: AtomicBool::new(false),
        }
    }
    fn cancel(&self) {
        // Once RUNNING, cancellation cannot pretend that synchronous work ended.
        let _ = self
            .phase
            .compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire);
    }
    fn claim(&self) -> bool {
        self.phase
            .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

struct Permit(&'static AtomicBool);
impl Permit {
    fn acquire(gate: &'static AtomicBool) -> Result<Self> {
        ensure!(
            gate.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "another native window-mode write has not completed"
        );
        Ok(Self(gate))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Pending {
    control: Arc<Control>,
    completion: Receiver<Completion>,
}

pub(crate) struct Worker {
    thread_id: u32,
    pending: Option<Pending>,
}
impl Worker {
    pub(crate) fn new(thread_id: u32) -> Self {
        Self {
            thread_id,
            pending: None,
        }
    }
    pub(crate) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(crate) fn completed(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.control.completed.load(Ordering::Acquire))
    }

    /// Actor has admitted this exact independent root and cleaned input. The
    /// closure rechecks its original ordinary desktop/session grant, rather than
    /// acquiring a new grant on this worker. It must not wait on the actor.
    pub(crate) fn submit(
        &mut self,
        target: &TrackedWindow,
        expected: Observation,
        action: Action,
        authorize: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let target = target.clone();
        let thread_id = self.thread_id;
        self.start(
            &IN_FLIGHT,
            move |control| {
                run(
                    control,
                    || {
                        let pixels = crate::native::PhysicalPixels::new()?;
                        authorize()?;
                        // WTS/session checks may take time. Native geometry/style
                        // and exact foreground are checked after that authority call.
                        action.prepare(&target, expected)?;
                        target.validate()?;
                        Ok(pixels)
                    },
                    |_pixels| {
                        let result = action.execute(&target, expected);
                        let observation = observe_after_execute(
                            &target,
                            action.expected_mode(expected),
                            result.is_ok(),
                        );
                        Completion::Finished {
                            result,
                            observation: observation.map(Box::new),
                        }
                    },
                )
            },
            move || crate::native::wake_thread(thread_id, crate::runtime::WAKE),
        )
    }

    pub(crate) fn cancel(&self) {
        if let Some(pending) = &self.pending {
            pending.control.cancel();
        }
    }

    pub(crate) fn try_complete(&mut self) -> Option<Completion> {
        let pending = self.pending.as_ref()?;
        let completion = match pending.completion.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Completion::Finished {
                result: Err(anyhow!("window-mode worker ended without completion")),
                observation: None,
            },
        };
        self.pending
            .take()
            .expect("retained completion owner")
            .control
            .observed
            .store(false, Ordering::Release);
        Some(completion)
    }

    fn start(
        &mut self,
        gate: &'static AtomicBool,
        operation: impl FnOnce(&Control) -> Completion + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        ensure!(
            !self.busy(),
            "previous window-mode completion has not been consumed"
        );
        let permit = Permit::acquire(gate)?;
        let control = Arc::new(Control::new());
        let work_control = control.clone();
        let (sender, completion) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("window-mode".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| operation(&work_control)))
                    .unwrap_or_else(|_| {
                        let error = anyhow!("window-mode worker panicked");
                        if work_control.phase.load(Ordering::Acquire) == RUNNING {
                            Completion::Finished {
                                result: Err(error),
                                observation: None,
                            }
                        } else {
                            Completion::Rejected(error)
                        }
                    });
                // No native work remains; even a dropped old actor cannot free this
                // lane prematurely and let a new actor race the outstanding write.
                drop(permit);
                let _ = sender.send(result);
                work_control.completed.store(true, Ordering::Release);
                if work_control.observed.load(Ordering::Acquire) {
                    wake();
                }
            })
            .context("start native window-mode worker")?;
        drop(handle); // Never join on the actor: a foreign WndProc can hang.
        self.pending = Some(Pending {
            control,
            completion,
        });
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.control.observed.store(false, Ordering::Release);
            pending.control.cancel();
        }
    }
}

fn run<T>(
    control: &Control,
    prepare: impl FnOnce() -> Result<T>,
    execute: impl FnOnce(T) -> Completion,
) -> Completion {
    if control.phase.load(Ordering::Acquire) == CANCELLED {
        return Completion::Cancelled;
    }
    let prepared = match prepare() {
        Ok(value) => value,
        Err(error) => return Completion::Rejected(error),
    };
    if !control.claim() {
        return Completion::Cancelled;
    }
    execute(prepared)
}

/// Cross-process `ShowWindow` posts the show-state transition to the target UI
/// thread and returns before that thread processes it. Poll boundedly (up to
/// 250 ms) until `inspect` stabilizes at `target_mode`; in-process or already-
/// settled windows return immediately on the first read with zero sleep.
fn observe_after_execute(
    target: &TrackedWindow,
    target_mode: Option<WindowMode>,
    succeeded: bool,
) -> Option<Observation> {
    let deadline = if succeeded {
        Instant::now() + Duration::from_millis(250)
    } else {
        Instant::now()
    };
    let mut last_observed = None;
    loop {
        match inspect(target) {
            Ok(obs) => {
                let settled = target_mode.is_none_or(|want| obs.mode() == want);
                if settled || Instant::now() >= deadline {
                    return Some(obs);
                }
                last_observed = Some(obs);
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<anyremote_windows_control::Error>(),
                    Some(anyremote_windows_control::Error::StateChanged)
                ) =>
            {
                if Instant::now() >= deadline {
                    return inspect(target).ok().or(last_observed);
                }
            }
            Err(_) => return last_observed,
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests;
