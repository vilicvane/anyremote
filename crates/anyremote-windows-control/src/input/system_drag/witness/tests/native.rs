use super::*;
use crate::WindowTracker;
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::WAIT_OBJECT_0,
        System::{
            StationsAndDesktops::*,
            Threading::{GetCurrentThreadId, WaitForSingleObject},
        },
        UI::{Accessibility::NotifyWinEvent, Input::KeyboardAndMouse::*},
    },
    core::{PCWSTR, w},
};

struct Desktop(HDESK, HDESK);
impl Desktop {
    fn new() -> Self {
        #[link(name = "imm32")]
        unsafe extern "system" {
            fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
        }
        // SAFETY: This fresh test thread creates a never-activated private
        // desktop; no user input or input-desktop switching occurs.
        unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteDragWitness-{}-{}",
                std::process::id(),
                GetCurrentThreadId()
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            let desktop = CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x10000000,
                None,
            )
            .unwrap();
            SetThreadDesktop(desktop).unwrap();
            // No text input is used. An implicit IME window would keep this
            // UI thread attached even after its three fixture windows close.
            assert!(ImmDisableIME(GetCurrentThreadId()).as_bool());
            Self(original, desktop)
        }
    }
}
impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: All windows and tracker threads have ended before this guard.
        unsafe {
            SetThreadDesktop(self.0).unwrap();
            CloseDesktop(self.1).unwrap();
        }
    }
}

struct Window(HWND);

#[test]
fn retiring_receiver_checks_its_own_queue_until_native_capture_ends() {
    use crate::{input::system_drag::receiver::CleanupQueue, window::OwnedHandle};
    use windows::Win32::System::Threading::{OpenThread, THREAD_SYNCHRONIZE};

    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let window = Window::new(None);
        // SAFETY: This test owns the thread and hidden HWND on its private desktop.
        let tid = unsafe { GetCurrentThreadId() };
        let queue = CleanupQueue::new(
            // SAFETY: The test retains its own live thread with wait-only access.
            OwnedHandle(unsafe { OpenThread(THREAD_SYNCHRONIZE, false, tid) }.unwrap()),
            tid,
        );
        assert!(queue.ensure_idle().is_ok());
        // SAFETY: Both calls affect only this thread's private queue.
        unsafe { SetCapture(window.0) };
        for _ in 0..2 {
            assert!(matches!(queue.ensure_idle(), Err(Error::CleanupPending)));
        }
        // SAFETY: Only this fixture owns capture on this private input queue.
        unsafe { ReleaseCapture() }.unwrap();
        assert!(queue.ensure_idle().is_ok());
    })
    .join()
    .unwrap();
}
impl Window {
    fn new(parent: Option<HWND>) -> Self {
        // SAFETY: Hidden STATIC windows belong only to this private UI thread.
        Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("drag witness fixture"),
                if parent.is_some() { WS_CHILD } else { WS_POPUP },
                0,
                0,
                20,
                20,
                parent,
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
    fn event(&self, kind: u32) {
        // SAFETY: Publish this fixture's own accessibility lifecycle through
        // the real WinEvent API. This is hook delivery coverage, not an OLE test.
        unsafe { NotifyWinEvent(kind, self.0, OBJID_CLIENT.0, 0) };
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: This thread created and owns the hidden fixture window.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn next_tick() {
    // SAFETY: Read-only tick queries share the native event timestamp domain.
    let initial = unsafe { GetTickCount() };
    let deadline = Instant::now() + Duration::from_secs(1);
    // SAFETY: Same read-only query; no thread/message/desktop mutation.
    while unsafe { GetTickCount() } == initial {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_new_source_subscription_cannot_confirm_an_already_queued_start() {
    use std::cell::RefCell;
    use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
    thread_local! { static SEEN: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) }; }
    unsafe extern "system" fn received(
        _: HWINEVENTHOOK,
        _: u32,
        _: HWND,
        _: i32,
        child: i32,
        _: u32,
        _: u32,
    ) {
        SEEN.with_borrow_mut(|v| v.push(child));
    }
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let root = Window::new(None);
        let registry = Registry::default();
        // SAFETY: This fixture and the event subscription run on this private desktop.
        let tid = unsafe { GetCurrentThreadId() };
        let armed = registry.arm(root.0.0 as usize, tid, false).unwrap();
        let mut subscription = after_submit::Subscription::default();
        subscription.refresh(&registry, Some(received));
        // SAFETY: These are two distinct accessible children of the test source.
        unsafe { NotifyWinEvent(EVENT_OBJECT_DRAGSTART, root.0, OBJID_CLIENT.0, 1) };
        armed.submitted.set(100).unwrap();
        subscription.refresh(&registry, Some(received));
        assert_ne!(
            armed.start_hook.load(std::sync::atomic::Ordering::Acquire),
            0
        );
        // SAFETY: Generated after registration; the earlier event has not been pumped.
        unsafe { NotifyWinEvent(EVENT_OBJECT_DRAGSTART, root.0, OBJID_CLIENT.0, 2) };
        let deadline = Instant::now() + Duration::from_secs(2);
        while SEEN.with_borrow(|v| v.is_empty()) {
            assert!(Instant::now() < deadline);
            let mut msg = MSG::default();
            // SAFETY: Only this fixture's private thread queue is pumped.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            std::thread::yield_now();
        }
        assert_eq!(SEEN.with_borrow(|v| v.clone()), [2]);
        registry.disarm(&armed);
        let next = registry.arm(root.0.0 as usize, tid, false).unwrap();
        next.submitted.set(100).unwrap();
        subscription.refresh(&registry, Some(received));
        assert_eq!(
            next.start_hook.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    })
    .join()
    .unwrap();
}

#[test]
fn desktop_source_witness_tracks_the_original_drag_without_a_drop_target_provider() {
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let root = Window::new(None);
        let child = Window::new(Some(root.0));
        let receiver = Window::new(None);
        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(root.0).unwrap();
        let thread = tracked.snapshot().unwrap().thread_id;
        let mut witness = Witness::arm(tracked, thread, 7).unwrap();
        witness.committed();
        next_tick();
        child.event(EVENT_OBJECT_DRAGSTART);
        // SAFETY: The fixture owns the capture window on an inactive private desktop.
        unsafe { SetCapture(receiver.0) };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match witness.observe_source(7, receiver.0).unwrap() {
                Observation::SourceCaptured => break,
                Observation::Pending => assert!(Instant::now() < deadline),
                other => panic!("unexpected source evidence: {other:?}"),
            }
        }
        // SAFETY: Release this fixture's capture. No real input was injected.
        unsafe { ReleaseCapture().unwrap() };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let before = tracker.revision();
            if witness.observe_source(7, receiver.0).unwrap() == Observation::Ended {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero());
            tracker.wait_for_change(before, Some(remaining)).unwrap();
        }
    })
    .join()
    .unwrap();
}

fn wait(witness: &mut Witness, tracker: &WindowTracker, receiver: HWND, expected: Observation) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let observed = witness.observe(1, receiver).unwrap();
        if observed == expected {
            return;
        }
        assert!(
            matches!(
                observed,
                Observation::Pending | Observation::SourceCaptured | Observation::InTarget
            ) || expected == Observation::Invalid && observed == Observation::Ended
        );
        assert!(
            Instant::now() < deadline,
            "witness never reached {expected:?}"
        );
        // SAFETY: The tracker owns this event throughout the bounded native wait.
        let wake = unsafe { WaitForSingleObject(tracker.change_event(), 2000) };
        assert_eq!(wake, WAIT_OBJECT_0);
    }
}

#[test]
fn real_hook_delivers_own_source_target_and_capture_lifecycle() {
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let root = Window::new(None);
        let child = Window::new(Some(root.0));
        let receiver = Window::new(None);
        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(root.0).unwrap();
        let thread = tracked.snapshot().unwrap().thread_id;
        // A private desktop with no system artwork is a complete empty
        // inventory. The optional observer can arm again after being dropped.
        let first = crate::input::system_drag::visual::Observer::arm(&tracked, thread, 1).unwrap();
        drop(first);
        let mut witness = Witness::arm(tracked.clone(), thread, 1).unwrap();
        let mut artwork = Witness::arm_visual(tracked.clone(), thread, 1).unwrap();
        witness.committed(); // No DOWN is injected on this private desktop.
        artwork.committed();
        let before = tracked.snapshot().unwrap();
        next_tick();
        child.event(EVENT_OBJECT_DRAGSTART);
        // SAFETY: Only this inactive desktop's own window receives capture.
        unsafe { SetCapture(receiver.0) };
        // The frame path can consume all currently available observations first.
        // The controller must still receive its full source and capture lineage.
        wait(
            &mut artwork,
            &tracker,
            receiver.0,
            Observation::SourceCaptured,
        );
        wait(
            &mut witness,
            &tracker,
            receiver.0,
            Observation::SourceCaptured,
        );
        child.event(EVENT_OBJECT_DRAGENTER);
        wait(&mut witness, &tracker, receiver.0, Observation::InTarget);
        assert_eq!(
            artwork.observe(1, receiver.0).unwrap(),
            Observation::SourceCaptured
        );
        let after = tracked.snapshot().unwrap();
        assert_eq!(after.input_revision, before.input_revision);
        assert_eq!(after.layout_revision, before.layout_revision);
        assert!(after.revision > before.revision);
        child.event(EVENT_OBJECT_DRAGLEAVE);
        wait(
            &mut witness,
            &tracker,
            receiver.0,
            Observation::SourceCaptured,
        );
        child.event(EVENT_OBJECT_DRAGENTER);
        wait(&mut witness, &tracker, receiver.0, Observation::InTarget);
        // Switch from a mapped target to independently validated workspace
        // pixels with its LEAVE queued. The original source still owns the drag.
        child.event(EVENT_OBJECT_DRAGLEAVE);
        assert_eq!(
            witness.observe_source(1, receiver.0).unwrap(),
            Observation::SourceCaptured
        );
        assert_eq!(
            witness.observe(1, receiver.0).unwrap(),
            Observation::SourceCaptured
        );
        // SAFETY: Releases only this private thread's own capture.
        unsafe { ReleaseCapture().unwrap() };
        child.event(EVENT_OBJECT_DRAGCOMPLETE);
        wait(&mut witness, &tracker, receiver.0, Observation::Ended);
        wait(&mut artwork, &tracker, receiver.0, Observation::Ended);
        child.event(EVENT_OBJECT_DRAGSTART);
        wait(&mut witness, &tracker, receiver.0, Observation::Invalid);
    })
    .join()
    .unwrap();
}

#[test]
fn native_capture_transfer_requires_the_uninterrupted_original_source() {
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let root = Window::new(None);
        let child = Window::new(Some(root.0));
        let other = Window::new(None);
        let receiver = Window::new(None);
        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(root.0).unwrap();
        let tid = tracked.snapshot().unwrap().thread_id;
        for (record_move, competing, expected) in [
            (true, false, Observation::SourceCaptured),
            (false, false, Observation::Pending),
            (true, true, Observation::Pending),
        ] {
            let mut witness = Witness::arm(tracked.clone(), tid, 1).unwrap();
            witness.committed();
            next_tick();
            // Motion insertion is modeled; no global input is sent.
            // SAFETY: Only this test thread's own hidden windows acquire mouse capture.
            unsafe { SetCapture(child.0) };
            if record_move {
                witness.record_motion(crate::input::system_drag::CapturedMotion {
                    origin: PointerOrigin::from_hit(tracked.clone(), child.0).unwrap(),
                    hwnd: child.0.0 as usize,
                    // SAFETY: A read-only timestamp from the WinEvent clock.
                    tick: unsafe { GetTickCount() },
                });
            }
            // SAFETY: Release only our own capture on the private desktop.
            unsafe { ReleaseCapture().unwrap() };
            if competing {
                // SAFETY: Simulate a competing root with the same native thread.
                unsafe {
                    SetCapture(other.0);
                    ReleaseCapture().unwrap()
                };
            }
            // SAFETY: This window stands in for the independently checked broker.
            unsafe { SetCapture(receiver.0) };
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let before = tracker.revision();
                let observed = witness.observe(1, receiver.0).unwrap();
                if witness.model.capture.is_some() {
                    assert_eq!(observed, expected);
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero());
                tracker.wait_for_change(before, Some(remaining)).unwrap();
            }
            // SAFETY: End the test's own capture before arming the following press.
            unsafe { ReleaseCapture().unwrap() };
            wait(&mut witness, &tracker, receiver.0, Observation::Ended);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn ordinary_release_matches_the_presented_surface_even_when_the_pixel_is_identical() {
    use crate::input::{ScreenPoint, system_drag::presented_source_point};
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let a = Window::new(None);
        let b = Window::new(None);
        let tracker = WindowTracker::new().unwrap();
        let source = tracker.track(a.0).unwrap();
        let other = tracker.track(b.0).unwrap();
        let pixel = ScreenPoint { x: 668, y: 386 };
        assert_eq!(
            presented_source_point(source.id(), Some((source.id(), pixel))).unwrap(),
            pixel
        );
        assert!(matches!(
            presented_source_point(source.id(), Some((other.id(), pixel))),
            Err(Error::OutsideTarget)
        ));
        assert!(matches!(
            presented_source_point(source.id(), None),
            Err(Error::CleanupPending)
        ));
    })
    .join()
    .unwrap();
}

#[test]
fn another_root_same_thread_and_changed_press_are_never_admitted() {
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let root = Window::new(None);
        let other = Window::new(None);
        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(root.0).unwrap();
        let thread = tracked.snapshot().unwrap().thread_id;
        {
            let mut witness = Witness::arm(tracked.clone(), thread, 1).unwrap();
            witness.committed();
            assert_eq!(witness.observe(2, other.0).unwrap(), Observation::Invalid);
            assert_eq!(witness.observe(1, other.0).unwrap(), Observation::Invalid);
        }
        let mut witness = Witness::arm(tracked, thread, 1).unwrap();
        witness.committed();
        next_tick();
        other.event(EVENT_OBJECT_DRAGSTART);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // A wake can describe an earlier fixture-window event. Only the
            // rejection of the other root establishes the assertion.
            let revision = tracker.revision();
            match witness.observe(1, other.0) {
                Err(Error::OutsideTarget) => break,
                Ok(Observation::Pending) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "missing foreign root's drag event");
                    tracker.wait_for_change(revision, Some(remaining)).unwrap();
                }
                other => panic!("unexpected witness result for another root: {other:?}"),
            }
        }
        assert_eq!(witness.observe(1, other.0).unwrap(), Observation::Invalid);
    })
    .join()
    .unwrap();
}

#[test]
fn a_mismatched_capture_record_ends_the_original_witness() {
    std::thread::spawn(|| {
        let _desktop = Desktop::new();
        let root = Window::new(None);
        let receiver = Window::new(None);
        let tracker = WindowTracker::new().unwrap();
        let root = tracker.track(root.0).unwrap();
        let thread = root.snapshot().unwrap().thread_id;
        let mut witness = Witness::arm(root, thread, 1).unwrap();
        witness.committed();
        next_tick();
        // Exercise the callback consumer with a mismatched thread. A native
        // capture notification's thread field is supplied by Windows.
        let other = std::thread::spawn(|| {
            // SAFETY: Reads the calling thread's identifier only.
            unsafe { GetCurrentThreadId() }
        })
        .join()
        .unwrap();
        let registry = witness.root.drag_witness_registry();
        // SAFETY: Reads Windows' monotonic WinEvent clock only.
        let mut capture = super::event(EVENT_SYSTEM_CAPTURESTART, receiver.0.0 as usize, unsafe {
            GetTickCount()
        });
        capture.thread = other;
        assert!(registry.record(capture));
        assert_eq!(
            witness.observe(1, receiver.0).unwrap(),
            Observation::Invalid
        );
        assert_eq!(
            witness.observe(1, receiver.0).unwrap(),
            Observation::Invalid
        );
    })
    .join()
    .unwrap();
}
