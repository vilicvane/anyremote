//! A native resize, with one narrowly evidenced DPI-inset correction, isolated
//! from the runtime actor. Application size constraints are never retried.
//!
//! Cancellation prevents entry into an operation that has not started. Once
//! native work starts, only its actual completion permits placement restoration
//! or cleanup acknowledgement. Drop never joins or proves cleanup complete.

use super::viewport_placement::{PlacementGeometry, ResizeDpiTransition};
use crate::native;
use anyhow::{Context, Result, anyhow, ensure};
use anyremote_windows_control::TrackedWindow;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::Instant,
};

mod correction;

const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;
const CORRECTING: u8 = 3;
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub(super) enum Completion {
    /// Native resize never began.
    Cancelled,
    /// The synchronous native call has returned (or preparation failed). A
    /// successful write may carry its immediate tracked-target readback, for
    /// matching an APP-clamped result during restoration. Missing readback does
    /// not undo write success. The actor still observes layout and a new frame.
    Finished(Result<Option<PlacementGeometry>>),
    /// Resize may have completed its first write before a correction failed.
    /// Preserve the last successful submission for conservative cleanup.
    Resized {
        result: Result<()>,
        applied: Option<ResizeReceipt>,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ResizeReceipt {
    pub submitted: anyremote_windows_control::Rect,
    pub client: [u32; 2],
    pub measured: Option<PlacementGeometry>,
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
        // Running work still owns completion. A cancellation also prevents the
        // optional second write unless that write already won its own CAS.
        self.phase.swap(CANCELLED, Ordering::AcqRel);
    }

    fn claim(&self) -> bool {
        self.phase
            .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn claim_correction(&self, deadline: Instant) -> bool {
        Instant::now() < deadline
            && self
                .phase
                .compare_exchange(RUNNING, CORRECTING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}

struct Permit(&'static AtomicBool);
impl Permit {
    fn acquire(gate: &'static AtomicBool) -> Result<Self> {
        ensure!(
            gate.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "another native viewport resize has not completed"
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

pub(super) struct Worker {
    thread_id: u32,
    pending: Option<Pending>,
}

impl Worker {
    pub(super) fn new(thread_id: u32) -> Self {
        Self {
            thread_id,
            pending: None,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Completion is a new external cleanup observation, even after the usual
    /// retry budget expires. The posted actor wake follows this Release store.
    pub(super) fn completed(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.control.completed.load(Ordering::Acquire))
    }

    /// Caller has already cleaned input and authorized this exact target. The
    /// retained target, rather than a numeric HWND/PID, moves into the worker.
    pub(super) fn submit(
        &mut self,
        target: &TrackedWindow,
        plan: native::ResizePlan,
        transition: Option<ResizeDpiTransition>,
        deadline: Instant,
    ) -> Result<()> {
        self.submit_completion(target, move |target, control| {
            let (result, applied) = correction::resize(target, plan, transition, deadline, || {
                control.claim_correction(deadline)
            });
            Completion::Resized { result, applied }
        })
    }

    /// An unwritten first press permits one translation, on the same Windows
    /// grant. Never apply the DPI correction or retry it against a newer scene.
    pub(super) fn fit_press(
        &mut self,
        target: &TrackedWindow,
        plan: native::ResizePlan,
        deadline: Instant,
        permit: crate::windows_session::ModePermit,
    ) -> Result<()> {
        self.submit_completion(target, move |target, _| {
            let (result, applied) = match permit.check() {
                Ok(()) => correction::resize(target, plan, None, deadline, || false),
                Err(error) => (Err(native::ResizeNotApplied(error).into()), None),
            };
            Completion::Resized { result, applied }
        })
    }

    /// Cross-monitor placement can run arbitrary APP window procedures, just like
    /// resizing. Keep the actor responsive and retain cleanup until native return.
    #[cfg(test)]
    pub(super) fn place(
        &mut self,
        target: &TrackedWindow,
        before: &anyremote_windows_control::WindowSnapshot,
        rect: anyremote_windows_control::Rect,
        destination: Option<native::WorkArea>,
    ) -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let size = [i32::try_from(rect.width())?, i32::try_from(rect.height())?];
        ensure!(size.iter().all(|n| *n > 0), "empty display placement");
        let (anchor, dpi, position, layout, maximized) = (
            before.window,
            before.dpi,
            before.position_revision,
            before.layout_revision,
            before.maximized,
        );
        self.submit_native(target, move |target, _control| {
            let observed = target.snapshot()?;
            if observed.window != anchor
                || observed.dpi != dpi
                || observed.position_revision != position
                || observed.layout_revision != layout
                || observed.maximized != maximized
                || observed.minimized
                || !observed.visible
            {
                anyhow::bail!(anyremote_windows_control::Error::StateChanged);
            }
            write_and_measure(
                || {
                    if let Some(area) = destination {
                        area.validate()?;
                    }
                    // SAFETY: same pinned root in physical pixels, with its observed
                    // placement still current. Do not activate or reorder any window.
                    unsafe {
                        SetWindowPos(
                            target.hwnd(),
                            None,
                            rect.left,
                            rect.top,
                            size[0],
                            size[1],
                            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                        )
                    }?;
                    Ok(())
                },
                || measure(target),
            )
        })
    }

    #[cfg(test)]
    fn submit_native(
        &mut self,
        target: &TrackedWindow,
        write: impl FnOnce(&TrackedWindow, &Control) -> Result<Option<PlacementGeometry>>
        + Send
        + 'static,
    ) -> Result<()> {
        self.submit_completion(target, move |target, control| {
            Completion::Finished(write(target, control))
        })
    }

    fn submit_completion(
        &mut self,
        target: &TrackedWindow,
        execute: impl FnOnce(&TrackedWindow, &Control) -> Completion + Send + 'static,
    ) -> Result<()> {
        let target = target.clone();
        let thread_id = self.thread_id;
        self.start(
            &IN_FLIGHT,
            move |control| {
                run_completed(
                    control,
                    || {
                        let pixels = native::PhysicalPixels::new()?;
                        target.validate()?;
                        Ok(pixels)
                    },
                    |_pixels| execute(&target, control),
                )
            },
            move || native::wake_thread(thread_id, super::WAKE),
        )
    }

    /// Does not clear busy. Even cancellation-before-start must be acknowledged
    /// by completion before the actor restores or releases its cleanup ownership.
    pub(super) fn cancel(&self) {
        if let Some(pending) = &self.pending {
            pending.control.cancel();
        }
    }

    pub(super) fn try_complete(&mut self) -> Option<Completion> {
        let pending = self.pending.as_ref()?;
        let result = match pending.completion.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            // The sender is exclusively owned by the work thread. Disconnection
            // cannot occur while that thread is still inside the native call.
            Err(TryRecvError::Disconnected) => Completion::Finished(Err(anyhow!(
                "viewport resize worker ended without a completion"
            ))),
        };
        self.pending
            .take()
            .expect("completion owner retained")
            .control
            .observed
            .store(false, Ordering::Release);
        Some(result)
    }

    fn start(
        &mut self,
        gate: &'static AtomicBool,
        operation: impl FnOnce(&Control) -> Completion + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        ensure!(
            !self.busy(),
            "previous viewport resize completion has not been consumed"
        );
        let permit = Permit::acquire(gate)?;
        let control = Arc::new(Control::new());
        let work_control = control.clone();
        let (sender, completion) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("viewport-resize".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| operation(&work_control)))
                    .unwrap_or_else(|_| {
                        Completion::Finished(Err(anyhow!("viewport resize worker panicked")))
                    });
                // No native work follows this boundary. Releasing the global lane
                // before publishing completion also covers a dropped former actor.
                drop(permit);
                let _ = sender.send(result);
                work_control.completed.store(true, Ordering::Release);
                if work_control.observed.load(Ordering::Acquire) {
                    wake();
                }
            })
            .context("start viewport resize worker")?;
        // Detach, never join: a hung APP may hold SetWindowPos indefinitely.
        drop(handle);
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

#[cfg(test)]
fn run<T>(
    control: &Control,
    prepare: impl FnOnce() -> Result<T>,
    execute: impl FnOnce(T) -> Result<Option<PlacementGeometry>>,
) -> Completion {
    run_completed(control, prepare, |prepared| {
        Completion::Finished(execute(prepared))
    })
}

fn run_completed<T>(
    control: &Control,
    prepare: impl FnOnce() -> Result<T>,
    execute: impl FnOnce(T) -> Completion,
) -> Completion {
    if control.phase.load(Ordering::Acquire) == CANCELLED {
        return Completion::Cancelled;
    }
    let prepared = match prepare() {
        Ok(value) => value,
        Err(error) => return Completion::Finished(Err(error)),
    };
    // Linearization point: cancellation that wins this CAS prevents the write.
    // A later cancellation retains Running until execute actually returns.
    if !control.claim() {
        return Completion::Cancelled;
    }
    execute(prepared)
}

#[cfg(test)]
fn write_and_measure(
    write: impl FnOnce() -> Result<()>,
    measure: impl FnOnce() -> Result<PlacementGeometry>,
) -> Result<Option<PlacementGeometry>> {
    write()?;
    // A WinEvent can invalidate an otherwise successful resize's immediate
    // snapshot. Retain native success without claiming geometry or retrying
    // either operation. Unknown geometry cannot authorize clamped restoration.
    Ok(measure().ok())
}

fn measure(target: &TrackedWindow) -> Result<PlacementGeometry> {
    let snapshot = postwrite_snapshot(target)?;
    Ok(PlacementGeometry {
        window: snapshot.window,
        client: crate::window_frame::root_content_rect(&snapshot),
        dpi: snapshot.dpi,
    })
}

fn postwrite_snapshot(target: &TrackedWindow) -> Result<anyremote_windows_control::WindowSnapshot> {
    // A native write may deliver its own WinEvent in the middle of the first
    // read. Reobserve once, without another write or a new completion budget.
    Ok(match target.snapshot() {
        Err(anyremote_windows_control::Error::StateChanged) => target.snapshot(),
        result => result,
    }?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn signal() -> (mpsc::SyncSender<()>, Receiver<()>) {
        mpsc::sync_channel(1)
    }

    fn receive(receiver: &Receiver<()>) {
        receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn cancellation_during_preparation_prevents_native_entry_but_requires_completion() {
        static GATE: AtomicBool = AtomicBool::new(false);
        let (prepared, preparing) = signal();
        let (resume, paused) = signal();
        let (wake, woken) = signal();
        let writes = Arc::new(AtomicU8::new(0));
        let work_writes = writes.clone();
        let mut worker = Worker::new(0);
        worker
            .start(
                &GATE,
                move |control| {
                    run(
                        control,
                        || {
                            prepared.send(()).unwrap();
                            receive(&paused);
                            Ok(())
                        },
                        |_| {
                            work_writes.fetch_add(1, Ordering::SeqCst);
                            Ok(None)
                        },
                    )
                },
                move || {
                    wake.send(()).unwrap();
                },
            )
            .unwrap();
        receive(&preparing);
        worker.cancel();
        assert!(worker.busy());
        assert!(!worker.completed());
        assert!(worker.try_complete().is_none());
        resume.send(()).unwrap();
        receive(&woken);
        assert!(worker.completed());
        assert!(matches!(worker.try_complete(), Some(Completion::Cancelled)));
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        assert!(!worker.busy());
    }

    #[test]
    fn running_resize_survives_cancel_and_blocks_restore_until_actual_return() {
        static GATE: AtomicBool = AtomicBool::new(false);
        let (entered, running) = signal();
        let (finish, held) = signal();
        let (wake, woken) = signal();
        let completed = Arc::new(AtomicBool::new(false));
        let work_completed = completed.clone();
        let mut worker = Worker::new(0);
        worker
            .start(
                &GATE,
                move |control| {
                    run(
                        control,
                        || Ok(()),
                        |_| {
                            entered.send(()).unwrap();
                            receive(&held);
                            work_completed.store(true, Ordering::Release);
                            Ok(None)
                        },
                    )
                },
                move || {
                    wake.send(()).unwrap();
                },
            )
            .unwrap();
        receive(&running);
        worker.cancel();
        assert!(worker.try_complete().is_none());
        assert!(!worker.completed());
        assert!(worker.busy());
        let mut other = Worker::new(0);
        assert!(
            other
                .start(&GATE, |_| Completion::Cancelled, || {})
                .is_err()
        );
        assert!(!completed.load(Ordering::Acquire));
        finish.send(()).unwrap();
        receive(&woken);
        assert!(worker.completed());
        assert!(matches!(
            worker.try_complete(),
            Some(Completion::Finished(Ok(None)))
        ));
        assert!(completed.load(Ordering::Acquire));
        assert!(!worker.busy());
    }

    #[test]
    fn dropping_actor_never_joins_or_releases_a_still_running_global_lane() {
        static GATE: AtomicBool = AtomicBool::new(false);
        let (entered, running) = signal();
        let (finish, held) = signal();
        let (exited, ended) = signal();
        let mut worker = Worker::new(0);
        worker
            .start(
                &GATE,
                move |control| {
                    run(
                        control,
                        || Ok(()),
                        |_| {
                            entered.send(()).unwrap();
                            receive(&held);
                            Ok(None)
                        },
                    )
                },
                || {},
            )
            .unwrap();
        receive(&running);
        let dropping = thread::spawn(move || {
            drop(worker);
            exited.send(()).unwrap();
        });
        receive(&ended);
        dropping.join().unwrap();
        assert!(Permit::acquire(&GATE).is_err());
        finish.send(()).unwrap();
        // The original task remains bounded even though nobody will consume its
        // result. This channel drop is not itself used as a restoration proof.
    }

    #[test]
    fn panic_is_a_failed_completion_after_native_stack_has_unwound() {
        static GATE: AtomicBool = AtomicBool::new(false);
        let (wake, woken) = signal();
        let mut worker = Worker::new(0);
        worker
            .start(
                &GATE,
                |_| panic!("synthetic native operation failure"),
                move || {
                    wake.send(()).unwrap();
                },
            )
            .unwrap();
        receive(&woken);
        match worker.try_complete() {
            Some(Completion::Finished(Err(error))) => {
                assert!(error.to_string().contains("panicked"))
            }
            _ => panic!("panic must not become native success"),
        }
        assert!(Permit::acquire(&GATE).is_ok());
    }

    #[test]
    fn pre_write_state_changed_is_a_completed_error_without_native_entry() {
        let control = Control::new();
        let completion = run(
            &control,
            || Err::<(), _>(anyremote_windows_control::Error::StateChanged.into()),
            |_| panic!("a failed native preparation cannot enter resize"),
        );
        match completion {
            Completion::Finished(Err(error)) => assert!(matches!(
                error.downcast_ref::<anyremote_windows_control::Error>(),
                Some(anyremote_windows_control::Error::StateChanged)
            )),
            _ => panic!("preserve the original observation failure"),
        }
    }

    #[test]
    fn post_write_state_changed_preserves_success_without_replay() {
        let control = Control::new();
        let mut writes = 0;
        let mut reads = 0;
        let completion = run(
            &control,
            || Ok(()),
            |_| {
                write_and_measure(
                    || {
                        writes += 1;
                        Ok(())
                    },
                    || {
                        reads += 1;
                        Err(anyremote_windows_control::Error::StateChanged.into())
                    },
                )
            },
        );
        assert!(matches!(completion, Completion::Finished(Ok(None))));
        assert_eq!((writes, reads), (1, 1));
    }

    #[test]
    fn successful_write_returns_exact_measured_geometry_including_app_clamp() {
        use anyremote_windows_control::Rect;

        let measured = PlacementGeometry {
            window: Rect {
                left: 120,
                top: 100,
                right: 936,
                bottom: 699,
            },
            client: Rect {
                left: 128,
                top: 131,
                right: 928,
                bottom: 691,
            },
            dpi: 120,
        };
        let completion = run(
            &Control::new(),
            || Ok(()),
            |_| write_and_measure(|| Ok(()), || Ok(measured)),
        );
        match completion {
            Completion::Finished(Ok(Some(actual))) => assert_eq!(actual, measured),
            _ => panic!("successful readback must retain its exact physical geometry"),
        }
    }

    #[test]
    fn failed_native_write_is_not_replaced_by_a_geometry_observation() {
        let error = write_and_measure(
            || Err(anyremote_windows_control::Error::StateChanged.into()),
            || panic!("failed write must not be presented as a measured success"),
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<anyremote_windows_control::Error>(),
            Some(anyremote_windows_control::Error::StateChanged)
        ));
    }

    mod native_stall {
        use super::*;
        use crate::runtime::cleanup::tests::native_test_desktop;
        use anyremote_windows_control::WindowTracker;
        use std::{sync::Mutex, time::Instant};
        use windows::{
            Win32::{
                Foundation::{HWND, LPARAM, LRESULT, WPARAM},
                System::{
                    StationsAndDesktops::{GetThreadDesktop, HDESK, SetThreadDesktop},
                    Threading::GetCurrentThreadId,
                },
                UI::WindowsAndMessaging::*,
            },
            core::w,
        };

        // Both native fixtures use the production process-wide resize lane.
        static NATIVE_TEST: Mutex<()> = Mutex::new(());

        fn await_native_entry(receiver: &Receiver<()>, worker: &mut Worker) {
            if let Err(wait) = receiver.recv_timeout(Duration::from_secs(5)) {
                panic!(
                    "fixture native entry failed: {wait}; worker {:?}",
                    worker.try_complete()
                );
            }
        }

        struct WindowState {
            armed: Arc<AtomicBool>,
            entered: mpsc::SyncSender<()>,
            release: Receiver<()>,
            clamp_outer: Option<[i32; 2]>,
        }

        unsafe extern "system" fn window_proc(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // SAFETY: WM_NCCREATE supplies our original stable boxed state. The
            // owning GUI thread keeps it alive through window destruction.
            unsafe {
                if message == WM_NCCREATE {
                    let create = &*(lparam.0 as *const CREATESTRUCTW);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
                }
                let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowState;
                if message == WM_WINDOWPOSCHANGING
                    && !state.is_null()
                    && (*state).armed.swap(false, Ordering::AcqRel)
                {
                    if let Some([width, height]) = (*state).clamp_outer {
                        let position = &mut *(lparam.0 as *mut WINDOWPOS);
                        position.cx = width;
                        position.cy = height;
                    }
                    let _ = (*state).entered.try_send(());
                    if (*state).clamp_outer.is_none() {
                        // This blocks only this owned hidden fixture's window proc.
                        // The bound also guarantees cleanup if the assertion fails.
                        let _ = (*state).release.recv_timeout(Duration::from_secs(5));
                    }
                }
                if message == WM_DESTROY {
                    PostQuitMessage(0);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }

        struct Fixture {
            hwnd: HWND,
            release: Option<mpsc::SyncSender<()>>,
            thread: Option<thread::JoinHandle<()>>,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                if let Some(release) = self.release.take() {
                    let _ = release.try_send(());
                }
                // SAFETY: this exact fixture HWND stays on the retained GUI
                // thread; only a normal close is posted, without input/focus.
                unsafe {
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                if let Some(thread) = self.thread.take() {
                    thread.join().unwrap();
                }
            }
        }

        fn fixture(clamp_outer: Option<[i32; 2]>) -> (Fixture, Arc<AtomicBool>, Receiver<()>) {
            let (ready, created) = mpsc::sync_channel(1);
            let (entered, running) = signal();
            let (release, held) = signal();
            let armed = Arc::new(AtomicBool::new(false));
            let work_armed = armed.clone();
            // SAFETY: borrow this isolated test's desktop, which outlives its
            // fixture and joined GUI thread. Do not change the input desktop.
            let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap().0 as usize };
            let gui = thread::spawn(move || {
                // SAFETY: fresh GUI thread has no HWND/hook yet; the test retains
                // this exact non-input desktop until the thread is joined.
                unsafe {
                    SetThreadDesktop(HDESK(desktop as *mut _)).unwrap();
                }
                let _pixels = native::PhysicalPixels::new().unwrap();
                let mut state = Box::new(WindowState {
                    armed: work_armed,
                    entered,
                    release: held,
                    clamp_outer,
                });
                let class = w!("AnyRemoteHiddenViewportResizeStallTest");
                let definition = WNDCLASSW {
                    lpszClassName: class,
                    lpfnWndProc: Some(window_proc),
                    ..Default::default()
                };
                // SAFETY: this thread owns the registered procedure, hidden HWND
                // and stable state. It never shows or activates the window.
                unsafe {
                    assert_ne!(RegisterClassW(&definition), 0);
                    let hwnd = CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        class,
                        None,
                        WS_OVERLAPPEDWINDOW,
                        40,
                        40,
                        300,
                        200,
                        None,
                        None,
                        None,
                        Some((&mut *state as *mut WindowState).cast()),
                    )
                    .unwrap();
                    ready.send(hwnd.0 as usize).unwrap();
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    UnregisterClassW(class, None).unwrap();
                }
            });
            let hwnd = HWND(created.recv_timeout(Duration::from_secs(5)).unwrap() as *mut _);
            let fixture = Fixture {
                hwnd,
                release: Some(release),
                thread: Some(gui),
            };
            (fixture, armed, running)
        }

        #[test]
        fn stalled_hidden_hwnd_leaves_actor_responsive_and_posts_real_completion_wake() {
            if native_test_desktop::isolated(concat!(
                module_path!(),
                "::stalled_hidden_hwnd_leaves_actor_responsive_and_posts_real_completion_wake"
            )) {
                return;
            }
            let _desktop = native_test_desktop::TestDesktop::new();
            let _lane = NATIVE_TEST.lock().unwrap();
            let (mut fixture, armed, running) = fixture(None);
            let tracker = WindowTracker::new().unwrap();
            let target = tracker.track(fixture.hwnd).unwrap();
            let mut message = MSG::default();
            // SAFETY: initialize and drain only this test actor's thread queue.
            let actor = unsafe {
                while PeekMessageW(
                    &mut message,
                    None,
                    super::super::super::WAKE,
                    super::super::super::WAKE,
                    PM_REMOVE,
                )
                .as_bool()
                {}
                GetCurrentThreadId()
            };
            let mut worker = Worker::new(actor);
            armed.store(true, Ordering::Release);
            worker
                .submit(
                    &target,
                    native::ResizePlan::new(
                        &target.snapshot().unwrap(),
                        [360, 240],
                        native::WorkArea::for_window(&target).unwrap(),
                    )
                    .unwrap(),
                    None,
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap();
            await_native_entry(&running, &mut worker);
            worker.cancel();
            assert!(worker.busy());
            assert!(!worker.completed());
            assert!(worker.try_complete().is_none());
            let marker = WM_APP + 231;
            // SAFETY: pointer-free marker targets this test's own actor. It must
            // be processed while the fixture still holds synchronous resize.
            unsafe {
                PostThreadMessageW(actor, marker, WPARAM(0), LPARAM(0)).unwrap();
                assert!(PeekMessageW(&mut message, None, marker, marker, PM_REMOVE).as_bool());
            }
            fixture.release.take().unwrap().send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                // SAFETY: wait/read only this actor's native message queue. This
                // observes the production PostThreadMessage completion signal.
                unsafe {
                    if PeekMessageW(
                        &mut message,
                        None,
                        super::super::super::WAKE,
                        super::super::super::WAKE,
                        PM_REMOVE,
                    )
                    .as_bool()
                    {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "worker completion never woke actor");
                    MsgWaitForMultipleObjectsEx(
                        None,
                        remaining.as_millis() as u32,
                        QS_POSTMESSAGE,
                        MWMO_INPUTAVAILABLE,
                    );
                }
            }
            assert!(worker.completed());
            match worker.try_complete() {
                Some(Completion::Resized { result, .. }) => {
                    result.unwrap();
                }
                _ => panic!("an entered native resize must return its actual completion"),
            }
            assert!(!worker.busy());
            drop(worker);
            drop(target);
            drop(tracker);
            drop(fixture);
        }

        #[test]
        fn hidden_hwnd_clamp_returns_the_actual_native_completion_geometry() {
            if native_test_desktop::isolated(concat!(
                module_path!(),
                "::hidden_hwnd_clamp_returns_the_actual_native_completion_geometry"
            )) {
                return;
            }
            let _desktop = native_test_desktop::TestDesktop::new();
            let _lane = NATIVE_TEST.lock().unwrap();
            let outer = [436, 337];
            let requested = [640, 480];
            let (fixture, armed, clamped) = fixture(Some(outer));
            let tracker = WindowTracker::new().unwrap();
            let target = tracker.track(fixture.hwnd).unwrap();
            let before = target.snapshot().unwrap();
            assert!(!before.visible);
            let mut worker = Worker::new(0);
            armed.store(true, Ordering::Release);
            worker
                .submit(
                    &target,
                    native::ResizePlan::new(
                        &before,
                        requested,
                        native::WorkArea::for_window(&target).unwrap(),
                    )
                    .unwrap(),
                    None,
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap();
            await_native_entry(&clamped, &mut worker);
            let deadline = Instant::now() + Duration::from_secs(5);
            let measured = loop {
                if let Some(completion) = worker.try_complete() {
                    break match completion {
                        Completion::Resized {
                            result: Ok(()),
                            applied:
                                Some(ResizeReceipt {
                                    measured: Some(measured),
                                    ..
                                }),
                        } => measured,
                        Completion::Resized { result: Ok(()), .. } => {
                            panic!("native clamp completed without a confirmed geometry readback")
                        }
                        Completion::Resized {
                            result: Err(error), ..
                        } => {
                            panic!("native clamp failed: {error:#}")
                        }
                        Completion::Cancelled => panic!("native clamp was not cancelled"),
                        Completion::Finished(_) => panic!("native resize returned a place receipt"),
                    };
                }
                assert!(Instant::now() < deadline, "native clamp did not complete");
                thread::yield_now();
            };
            let actual = target.snapshot().unwrap();
            assert_eq!(measured.window, actual.window);
            assert_eq!(measured.client, actual.client);
            assert_eq!(measured.dpi, actual.dpi);
            assert_eq!(
                [actual.window.width(), actual.window.height()],
                outer.map(|axis| axis as u32)
            );
            assert_eq!(
                [actual.client.width(), actual.client.height()],
                [
                    outer[0] as u32 - (before.window.width() - before.client.width()),
                    outer[1] as u32 - (before.window.height() - before.client.height()),
                ]
            );
            assert_ne!([actual.client.width(), actual.client.height()], requested);
            assert_eq!(
                [actual.window.left, actual.window.top, actual.dpi as i32],
                [before.window.left, before.window.top, before.dpi as i32]
            );
            assert!(!actual.visible);
            assert!(!actual.foreground);
            assert!(!worker.busy());
            drop(worker);
            drop(target);
            drop(tracker);
            drop(fixture);
        }
    }
}
