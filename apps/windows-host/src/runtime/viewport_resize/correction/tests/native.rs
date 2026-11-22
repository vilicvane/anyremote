//! Native hidden-HWND regression for deferred custom non-client layout. Its
//! prior-DPI history is synthetic; this does not replace a VM display transition.
use super::*;
use crate::runtime::cleanup::tests::native_test_desktop;
use anyremote_windows_control::WindowTracker;
use std::cell::Cell;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

struct State {
    armed: Cell<bool>,
    changed: Cell<bool>,
    writes: Cell<usize>,
    clamp: Option<usize>,
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: this own-thread fixture installs a live boxed State at creation;
    // User32 supplies each message-specific structure and the box outlives HWND.
    unsafe {
        if msg == WM_NCCREATE {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (*(lp.0 as *const CREATESTRUCTW)).lpCreateParams as isize,
            );
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State;
        if !state.is_null() {
            let state = &*state;
            if msg == WM_WINDOWPOSCHANGING && state.armed.get() {
                let position = &mut *(lp.0 as *mut WINDOWPOS);
                if !position.flags.contains(SWP_NOSIZE) {
                    state.writes.set(state.writes.get() + 1);
                    state.changed.set(true);
                    if state.clamp == Some(state.writes.get()) {
                        position.cx -= 1;
                    }
                }
            }
            if msg == WM_NCCALCSIZE {
                let rect = if wp.0 != 0 {
                    &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]
                } else {
                    &mut *(lp.0 as *mut windows::Win32::Foundation::RECT)
                };
                let [left, top, right, bottom] = if state.changed.get() {
                    [11, 45, 11, 11]
                } else {
                    [8, 31, 8, 8]
                };
                rect.left += left;
                rect.top += top;
                rect.right -= right;
                rect.bottom -= bottom;
                return LRESULT(0);
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

struct Fixture(HWND);
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: this hidden fixture belongs to the current isolated thread.
        unsafe {
            DestroyWindow(self.0).unwrap();
        }
    }
}

#[test]
fn hidden_native_inset_change_corrects_once_and_respects_clamp_and_cancel() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::hidden_native_inset_change_corrects_once_and_respects_clamp_and_cancel"
    )) {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _pixels = crate::native::PhysicalPixels::new().unwrap();
    let class = w!("AnyRemoteInsetCorrectionHiddenTest");
    // SAFETY: class and procedure exist only for these owned hidden HWNDs.
    unsafe {
        assert_ne!(
            RegisterClassW(&WNDCLASSW {
                lpszClassName: class,
                lpfnWndProc: Some(procedure),
                ..Default::default()
            }),
            0
        );
    }
    // First write clamp, second write clamp, and cancellation remain observable.
    for (clamp, permit, expected_writes, expected_client) in [
        (None, true, 2, [816, 552]),
        (Some(1), true, 1, [809, 535]),
        (Some(2), true, 2, [815, 552]),
        (None, false, 1, [810, 535]),
    ] {
        let mut state = Box::new(State {
            armed: Cell::new(false),
            changed: Cell::new(false),
            writes: Cell::new(0),
            clamp,
        });
        // SAFETY: no WS_VISIBLE and no activation/input operation; stable state
        // remains alive until normal destruction on this non-input desktop.
        let fixture = Fixture(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                None,
                WS_OVERLAPPEDWINDOW,
                40,
                40,
                900,
                720,
                None,
                None,
                None,
                Some((&mut *state as *mut State).cast()),
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.0).unwrap();
        let before = Sample::capture(&target).unwrap();
        assert!(!before.visible);
        assert_eq!(insets(before.geometry), Some([8, 31, 8, 8]));
        let scale = ResizeDpiTransition {
            // The regression exercises real NCCALCSIZE/SetWindowPos/readback,
            // while supplying a clearly synthetic previous DPI history.
            before: PlacementGeometry {
                dpi: before.geometry.dpi / 2,
                ..before.geometry
            },
            device: before.device,
            dpi: before.geometry.dpi,
        };
        state.armed.set(true);
        let result = resize(&target, [816, 552], Some(scale), || permit)
            .unwrap()
            .unwrap();
        let actual = target.snapshot().unwrap();
        assert_eq!(extent(actual.client), expected_client);
        assert_eq!(state.writes.get(), expected_writes);
        assert_eq!(result.window, actual.window);
        assert_eq!(result.client, actual.client);
        assert_eq!([actual.window.left, actual.window.top], [40, 40]);
        assert!(!actual.visible);
        assert!(!actual.foreground);
        drop(target);
        drop(tracker);
        drop(fixture);
        drop(state);
    }
    // SAFETY: every class window was normally destroyed above.
    unsafe {
        UnregisterClassW(class, None).unwrap();
    }
}
