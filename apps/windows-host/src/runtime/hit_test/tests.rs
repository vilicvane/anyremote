use super::*;
mod presented;
use crate::runtime::cleanup::tests::native_test_desktop;
use anyremote_windows_control::WindowTracker;
use std::{cell::Cell, sync::OnceLock};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, LRESULT, RECT},
        System::{
            LibraryLoader::GetModuleHandleW,
            StationsAndDesktops::{GetThreadDesktop, HDESK, SetThreadDesktop},
            Threading::GetCurrentThreadId,
        },
    },
    core::w,
};

struct State {
    hit: Cell<i32>,
    queries: Cell<u32>,
    presses: Cell<u32>,
    destroy_on_hit: Cell<bool>,
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: this fixture class receives a retained State only during creation;
    // every instance and state is destroyed on its original private UI thread.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State;
        if let Some(state) = state.as_ref() {
            match message {
                WM_NCHITTEST => {
                    state.queries.set(state.queries.get() + 1);
                    if state.destroy_on_hit.replace(false) {
                        DestroyWindow(hwnd).unwrap();
                    }
                    return LRESULT(state.hit.get() as isize);
                }
                WM_NCLBUTTONDOWN => {
                    // A child is free to consume its own caption press. This is
                    // deliberately not a request to move its ancestor.
                    state.presses.set(state.presses.get() + 1);
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, message, wp, lp)
    }
}

struct Window {
    hwnd: HWND,
    state: Box<State>,
}

fn disable_fixture_thread_ime() {
    #[link(name = "imm32")]
    unsafe extern "system" {
        fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
    }
    // SAFETY: called on each private fixture UI thread before its first HWND.
    // These hit tests use no text. An implicit IME can retain this desktop.
    assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });
}

impl Window {
    fn new(parent: Option<HWND>, rect: [i32; 4], hit: i32) -> Self {
        static CLASS: OnceLock<()> = OnceLock::new();
        CLASS.get_or_init(|| {
            // SAFETY: process-local class and static callback, registered once.
            unsafe {
                assert_ne!(
                    RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(procedure),
                        hInstance: HINSTANCE(GetModuleHandleW(None).unwrap().0),
                        lpszClassName: w!("AnyRemote.Private.HitTest"),
                        ..Default::default()
                    }),
                    0
                );
            }
        });
        let state = Box::new(State {
            hit: Cell::new(hit),
            queries: Cell::new(0),
            presses: Cell::new(0),
            destroy_on_hit: Cell::new(false),
        });
        let [x, y, width, height] = rect;
        // SAFETY: callers run only on their newly created non-input desktop.
        // Visible own HWNDs are required for native hit testing; no activation.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("AnyRemote.Private.HitTest"),
                w!("own hit fixture"),
                WS_VISIBLE | if parent.is_some() { WS_CHILD } else { WS_POPUP },
                x,
                y,
                width,
                height,
                parent,
                None,
                Some(HINSTANCE(GetModuleHandleW(None).unwrap().0)),
                Some(std::ptr::from_ref(state.as_ref()).cast()),
            )
            .unwrap()
        };
        Self { hwnd, state }
    }

    fn root() -> Self {
        disable_fixture_thread_ime();
        Self::new(None, [100, 100, 500, 300], HTCAPTION as i32)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: exact self-owned HWND, destroyed only on its original thread.
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                DestroyWindow(self.hwnd).unwrap();
            }
        }
    }
}

fn query(target: &TrackedWindow, screen: [i32; 2]) -> Result<(WindowHit, bool)> {
    native_hit(&Work {
        target: target.clone(),
        screen,
    })
    .map(|hit| (hit.hit, hit.observe_root))
}

fn rect(hwnd: HWND) -> RECT {
    let mut value = RECT::default();
    // SAFETY: read only a live fixture window into a local output.
    unsafe { GetWindowRect(hwnd, &mut value).unwrap() };
    value
}

/// Run the production query from a separate thread while the owner is not
/// pumping. A missing child reply must preserve ordinary source input.
fn worker_query(target: &TrackedWindow, screen: [i32; 2]) -> Result<(WindowHit, bool)> {
    // SAFETY: borrowed private desktop retained by native_test_desktop::run.
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() }.0 as usize;
    let target = target.clone();
    thread::spawn(move || {
        // SAFETY: fresh thread has no GUI resources; private desktop stays live.
        unsafe { SetThreadDesktop(HDESK(desktop as *mut _)).unwrap() };
        query(&target, screen)
    })
    .join()
    .unwrap()
}

fn receive_ui<T>(receiver: &channel::Receiver<T>) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        // Cross-thread child creation may synchronously notify its parent.
        // Pump only this fixture thread's private queue until real readiness.
        let mut message = MSG::default();
        // SAFETY: own private queue and a valid local message buffer.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
        match receiver.try_recv() {
            Ok(value) => return value,
            Err(channel::TryRecvError::Disconnected) => panic!("child creation failed"),
            Err(channel::TryRecvError::Empty) => {}
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "private child acknowledgement deadline"
        );
        // SAFETY: wait for private queue activity, with one absolute deadline.
        unsafe {
            MsgWaitForMultipleObjectsEx(
                None,
                remaining.as_millis() as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
    }
}

#[test]
fn structural_child_prevents_root_caption_fallback() {
    native_test_desktop::run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let root = Window::root();
        let child = Window::new(Some(root.hwnd), [20, 20, 160, 60], HTTRANSPARENT);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(root.hwnd).unwrap();
        let screen = POINT { x: 130, y: 130 };
        // Same-thread HTTRANSPARENT is a native way to expose the root to WFP
        // while geometric child lookup retains a visible child. This reproduces
        // the disagreement, not a DirectComposition renderer or actual input.
        // SAFETY: native read-only probes of our private window hierarchy.
        unsafe {
            assert_eq!(WindowFromPoint(screen), root.hwnd);
            assert_eq!(
                ChildWindowFromPointEx(
                    root.hwnd,
                    POINT { x: 30, y: 30 },
                    CWP_SKIPINVISIBLE | CWP_SKIPDISABLED
                ),
                child.hwnd
            );
        }
        for hit in [HTCAPTION, HTTOP, HTCLIENT] {
            root.state.hit.set(hit as i32);
            assert_eq!(
                query(&target, [130, 130]).unwrap(),
                (WindowHit::Client, true)
            );
        }
        drop(child);
        for (hit, expected) in [
            (HTCAPTION, WindowHit::Caption),
            (HTTOP, WindowHit::Top),
            (HTCLIENT, WindowHit::Client),
        ] {
            root.state.hit.set(hit as i32);
            assert_eq!(
                query(&target, [130, 130]).unwrap(),
                (expected, hit == HTCLIENT)
            );
        }
    });
}

#[test]
fn child_caption_top_and_controls_keep_original_input() {
    native_test_desktop::run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let root = Window::root();
        let child = Window::new(Some(root.hwnd), [20, 20, 160, 60], HTCLIENT as i32);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(root.hwnd).unwrap();
        for hit in [HTCAPTION, HTTOP, HTCLIENT] {
            child.state.hit.set(hit as i32);
            assert_eq!(
                worker_query(&target, [130, 130]).unwrap(),
                (WindowHit::Client, true)
            );
        }
        assert_eq!(child.state.queries.get(), 0);
        assert_eq!(root.state.queries.get(), 0);
        let before = rect(root.hwnd);
        // SAFETY: deliberate scalar message only to our own child's handler;
        // no SendInput, no root action, no foreground or user gesture claim.
        unsafe {
            SendMessageW(
                child.hwnd,
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(LPARAM(0)),
            )
        };
        assert_eq!(child.state.presses.get(), 1);
        assert_eq!(rect(root.hwnd), before);
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: this fixture's current GUI thread and local output.
        unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut gui).unwrap() };
        assert!(!gui.flags.contains(GUI_INMOVESIZE));
    });
}

#[test]
fn only_the_child_at_the_physical_pixel_can_offer_caption_feedback() {
    native_test_desktop::run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let root = Window::root();
        let child = Window::new(Some(root.hwnd), [20, 20, 160, 60], HTCAPTION as i32);
        let tracker = WindowTracker::new().unwrap();
        let work = Work {
            target: tracker.track(root.hwnd).unwrap(),
            screen: [130, 130],
        };
        for (code, expected) in [
            (HTCAPTION as i32, Some(child.hwnd.0 as usize)),
            (HTTOP as i32, None),
            (HTCLIENT as i32, None),
            (HTTRANSPARENT, None),
        ] {
            child.state.hit.set(code);
            let hit = native_hit(&work).unwrap();
            assert_eq!((hit.hit, hit.observe_root), (WindowHit::Client, true));
            assert_eq!(hit.caption_child, expected, "child hit {code}");
        }
        child.state.hit.set(HTCAPTION as i32);
        let screen = POINT { x: 130, y: 130 };
        assert!(caption_receiver(root.hwnd, screen, child.hwnd));
        let cover = Window::new(None, [100, 100, 180, 150], HTCLIENT as i32);
        // SAFETY: change only the ordering of the two private fixture windows.
        unsafe {
            SetWindowPos(
                cover.hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
            .unwrap();
        }
        assert!(!caption_receiver(root.hwnd, screen, child.hwnd));
        drop(cover);
        drop(child);
        let hit = native_hit(&work).unwrap();
        assert_eq!(hit.caption_child, None);
    });
}

#[test]
fn other_thread_child_and_unrelated_occluder_do_not_offer_root_drag() {
    native_test_desktop::run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let root = Window::root();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(root.hwnd).unwrap();
        // SAFETY: caller retains this private desktop until the child joins.
        let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() }.0 as usize;
        // SAFETY: current private owner thread, used only for a scalar ready wake.
        let owner_thread = unsafe { GetCurrentThreadId() };
        let parent = root.hwnd.0 as usize;
        let (ready, receive) = channel::sync_channel(1);
        let (stop, stopped) = channel::sync_channel::<()>(1);
        let (finished, exited) = channel::sync_channel(1);
        let child = thread::spawn(move || {
            // SAFETY: fresh thread uses only the retained private desktop.
            unsafe { SetThreadDesktop(HDESK(desktop as *mut _)).unwrap() };
            disable_fixture_thread_ime();
            let _pixels = native::PhysicalPixels::new().unwrap();
            let child = Window::new(
                Some(HWND(parent as *mut _)),
                [20, 20, 160, 60],
                HTCAPTION as i32,
            );
            ready.send(child.hwnd.0 as usize).unwrap();
            // SAFETY: exact retained fixture owner; wake has no pointer payload.
            unsafe { PostThreadMessageW(owner_thread, WM_APP + 91, WPARAM(0), LPARAM(0)).unwrap() };
            let _ = stopped.recv();
            drop(child);
            finished.send(()).unwrap();
            // SAFETY: exact parent is still pumping its private queue during teardown.
            unsafe { PostThreadMessageW(owner_thread, WM_APP + 91, WPARAM(0), LPARAM(0)).unwrap() };
        });
        let hwnd = HWND(receive_ui(&receive) as *mut _);
        // SAFETY: exact live fixture relationship and point only.
        let actual = unsafe { WindowFromPoint(POINT { x: 130, y: 130 }) };
        let result = query(&target, [130, 130]);
        drop(stop);
        receive_ui(&exited);
        child.join().unwrap();
        assert_eq!(actual, hwnd);
        assert_eq!(result.unwrap(), (WindowHit::Client, false));
        let cover = Window::new(None, [100, 100, 180, 150], HTCLIENT as i32);
        // SAFETY: only our non-input desktop root is placed above our other root.
        unsafe {
            SetWindowPos(
                cover.hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
            .unwrap()
        };
        assert_eq!(
            query(&target, [130, 130]).unwrap(),
            (WindowHit::Other, false)
        );
    });
}

#[test]
fn unresponsive_or_ended_root_cannot_authorize_frame_action() {
    native_test_desktop::run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let root = Window::root();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(root.hwnd).unwrap();
        assert_eq!(
            worker_query(&target, [130, 130]).unwrap(),
            (WindowHit::Other, false)
        );
        assert_eq!(
            query(&target, [40_000, 130]).unwrap(),
            (WindowHit::Other, false)
        );
        root.state.destroy_on_hit.set(true);
        // On the same UI thread WFP may invoke the handler before the explicit
        // root message. Either path must deny all local frame/drag authority.
        assert!(matches!(
            query(&target, [130, 130]),
            Err(_) | Ok((WindowHit::Other, false))
        ));
        assert!(target.validate().is_err());
    });
}
