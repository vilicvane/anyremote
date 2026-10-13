//! Native window observation on a never-activated desktop, without input injection.
#![cfg(windows)]

use anyremote_windows_control::{Error, TrackedWindow, WindowSnapshot, WindowTracker};
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM},
        System::{
            StationsAndDesktops::*,
            Threading::{GetCurrentThreadId, WaitForSingleObject},
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: changes this fixture thread only; its windows are created afterwards.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self(previous))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: restore this thread's saved context after destroying its windows.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

struct IsolatedDesktop {
    original: HDESK,
    isolated: HDESK,
}

impl IsolatedDesktop {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: this fresh thread has created no windows or hooks. The new
        // desktop is never made the input desktop; both handles remain live.
        unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId())?;
            let name: Vec<_> = format!("AnyRemoteControlTest-{}", std::process::id())
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let isolated = CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x10000000,
                None,
            )?;
            if let Err(error) = SetThreadDesktop(isolated) {
                let _ = CloseDesktop(isolated);
                return Err(error);
            }
            Ok(Self { original, isolated })
        }
    }
}

impl Drop for IsolatedDesktop {
    fn drop(&mut self) {
        // SAFETY: window and tracker guards are dropped first. The original
        // desktop is borrowed; only the handle created by this test is closed.
        unsafe {
            let _ = SetThreadDesktop(self.original);
            let _ = CloseDesktop(self.isolated);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows supplied these parameters for our registered class.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct WindowClass;

impl WindowClass {
    fn register() -> windows::core::Result<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("AnyRemoteControlCrateFixture"),
            ..Default::default()
        };
        // SAFETY: the static class name and proc remain valid until unregister.
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self)
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        // SAFETY: all windows of this test-owned class have already been destroyed.
        unsafe {
            let _ = UnregisterClassW(
                w!("AnyRemoteControlCrateFixture"),
                Some(HINSTANCE::default()),
            );
        }
    }
}

struct Window(HWND);

impl Window {
    fn new(owner: Option<HWND>) -> windows::core::Result<Self> {
        Self::with_style(owner, WS_EX_NOACTIVATE)
    }

    fn with_style(owner: Option<HWND>, style: WINDOW_EX_STYLE) -> windows::core::Result<Self> {
        // SAFETY: the class is registered, the optional owner is our live window,
        // and this thread remains on the never-activated test desktop.
        unsafe {
            CreateWindowExW(
                style,
                w!("AnyRemoteControlCrateFixture"),
                w!("Window observation fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                40,
                50,
                360,
                240,
                owner,
                None,
                Some(HINSTANCE::default()),
                None,
            )
            .map(Self)
        }
    }

    fn destroy(&mut self) -> windows::core::Result<()> {
        if !self.0.0.is_null() {
            // SAFETY: this thread owns the live fixture window.
            unsafe { DestroyWindow(self.0)? };
            self.0 = HWND::default();
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: no new windows are created during teardown; an owned popup
        // may already have been destroyed together with its owner.
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            let _ = self.destroy();
        }
    }
}

fn changed_until(
    tracker: &WindowTracker,
    mut condition: impl FnMut() -> TestResult<bool>,
) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let revision = tracker.revision();
        if condition()? {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("window observation deadline expired".into());
        }
        // Only a failure deadline is timed. Normal progress follows WinEvents.
        tracker.wait_for_change(revision, Some(remaining))?;
    }
}

fn expect_notification(tracker: &WindowTracker, before: u64) -> TestResult {
    // SAFETY: The tracker retains its borrowed event during this bounded wait.
    if unsafe { WaitForSingleObject(tracker.change_event(), 5000) } != WAIT_OBJECT_0 {
        return Err("native change event did not wake the message-loop consumer".into());
    }
    if tracker.wait_for_change(before, Some(Duration::from_secs(5)))? == before {
        return Err("native window change did not wake the observer".into());
    }
    Ok(())
}

fn snapshot(tracker: &WindowTracker, window: &TrackedWindow) -> TestResult<WindowSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let revision = tracker.revision();
        match window.snapshot() {
            Ok(snapshot) => return Ok(snapshot),
            Err(Error::StateChanged) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("window did not reach a stable snapshot".into());
                }
                tracker.wait_for_change(revision, Some(remaining))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn inspect(tracker: &WindowTracker, window: &TrackedWindow) -> TestResult {
    let snapshot = snapshot(tracker, window)?;
    assert_eq!(snapshot.id, window.id());
    assert_eq!(snapshot.hwnd, window.hwnd());
    assert_eq!(snapshot.pid, std::process::id());
    assert!(snapshot.thread_id > 0);
    assert!(snapshot.window.width() > 0 && snapshot.window.height() > 0);
    assert!(snapshot.client.width() > 0 && snapshot.client.height() > 0);
    assert!(snapshot.dpi > 0);
    window.validate()?;
    Ok(())
}

#[test]
fn isolated_windows_keep_identity_and_separate_position_from_layout() {
    std::thread::spawn(|| -> TestResult {
        let _desktop = IsolatedDesktop::new()?;
        let _pixels = PhysicalPixels::new()?;
        let tracker = WindowTracker::new()?;
        let _class = WindowClass::register()?;
        let mut root = Window::new(None)?;
        let independent = Window::new(None)?;
        let popup = Window::new(Some(root.0))?;
        let tracked = tracker.track(root.0)?;
        let other = tracker.track(independent.0)?;
        let owned = tracker.track(popup.0)?;
        inspect(&tracker, &tracked)?;
        inspect(&tracker, &other)?;
        inspect(&tracker, &owned)?;
        assert_eq!(tracker.track(root.0)?.id(), tracked.id());
        assert_ne!(tracked.id(), other.id());
        assert_ne!(tracked.id(), owned.id());
        assert_eq!(snapshot(&tracker, &owned)?.owner, Some(root.0));
        assert_eq!(snapshot(&tracker, &other)?.owner, None);

        let mirrored = Window::with_style(None, WS_EX_NOACTIVATE | WS_EX_LAYOUTRTL)?;
        let mirrored = tracker.track(mirrored.0)?;
        let rtl = snapshot(&tracker, &mirrored)?;
        let mut native_client = RECT::default();
        // SAFETY: this is the live mirrored fixture, and output storage is valid.
        unsafe { GetClientRect(mirrored.hwnd(), &mut native_client)? };
        assert_eq!(
            rtl.client.width(),
            (native_client.right - native_client.left) as u32
        );
        assert!(rtl.client.left >= rtl.window.left);
        assert!(rtl.client.right <= rtl.window.right);
        assert!(rtl.client.top >= rtl.window.top);
        assert!(rtl.client.bottom <= rtl.window.bottom);

        let initial = snapshot(&tracker, &tracked)?;
        let before_move = tracker.revision();
        // SAFETY: this changes only our window on the never-activated desktop.
        unsafe {
            SetWindowPos(
                root.0,
                None,
                100,
                130,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        expect_notification(&tracker, before_move)?;
        changed_until(&tracker, || {
            Ok(snapshot(&tracker, &tracked)?.position_revision > initial.position_revision)
        })?;
        let moved = snapshot(&tracker, &tracked)?;
        assert_eq!(moved.id, initial.id);
        assert_eq!(moved.layout_revision, initial.layout_revision);
        assert_eq!(moved.window.width(), initial.window.width());
        assert_eq!(moved.window.height(), initial.window.height());

        let before_resize = tracker.revision();
        // SAFETY: resizing this fixture cannot activate or reorder user windows.
        unsafe {
            SetWindowPos(
                root.0,
                None,
                0,
                0,
                480,
                320,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        expect_notification(&tracker, before_resize)?;
        changed_until(&tracker, || {
            Ok(snapshot(&tracker, &tracked)?.layout_revision > moved.layout_revision)
        })?;
        let resized = snapshot(&tracker, &tracked)?;
        assert_eq!(resized.id, initial.id);
        assert_eq!(resized.window.width(), 480);
        assert_eq!(resized.window.height(), 320);

        let before_hide = tracker.revision();
        // SAFETY: visibility changes are limited to the test desktop.
        unsafe {
            let _ = ShowWindow(root.0, SW_HIDE);
        }
        expect_notification(&tracker, before_hide)?;
        changed_until(&tracker, || Ok(!snapshot(&tracker, &tracked)?.visible))?;
        let hidden = snapshot(&tracker, &tracked)?;
        assert!(hidden.input_revision > resized.input_revision);
        let before_show = tracker.revision();
        // SAFETY: SW_SHOWNOACTIVATE does not select an input window.
        unsafe {
            let _ = ShowWindow(root.0, SW_SHOWNOACTIVATE);
        }
        expect_notification(&tracker, before_show)?;
        changed_until(&tracker, || Ok(snapshot(&tracker, &tracked)?.visible))?;
        assert_eq!(tracked.id(), initial.id);

        let before_destroy = tracker.revision();
        root.destroy()?;
        expect_notification(&tracker, before_destroy)?;
        changed_until(&tracker, || Ok(tracked.validate().is_err()))?;
        assert!(owned.validate().is_err());
        inspect(&tracker, &other)?;

        let replacement_window = Window::new(None)?;
        let replacement = tracker.track(replacement_window.0)?;
        assert_ne!(replacement.id(), initial.id);
        inspect(&tracker, &replacement)?;
        drop(tracker);
        assert!(other.validate().is_err());
        assert!(replacement.validate().is_err());
        Ok(())
    })
    .join()
    .expect("isolated window test thread panicked")
    .expect("isolated window observation failed");
}
