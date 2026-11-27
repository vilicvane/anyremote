//! Private non-input desktop and exact-child test isolation. Never switches
//! the input desktop, shows windows, or grants native input authority. Construct
//! before any UI, and drop after every fixture, tracker and COM apartment.
use anyremote_windows_control::{TrackedWindow, WindowSnapshot, WindowTracker};
use std::{
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Command as ProcessCommand, Stdio},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::{
            Com::CoCreateGuid,
            StationsAndDesktops::{
                CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEWINDOW,
                DESKTOP_HOOKCONTROL, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, GetThreadDesktop,
                HDESK, SetThreadDesktop,
            },
            Threading::{GetCurrentThreadId, WaitForSingleObject},
        },
        UI::{
            Accessibility::NotifyWinEvent,
            WindowsAndMessaging::{
                EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_STATECHANGE, OBJID_WINDOW,
            },
        },
    },
    core::PCWSTR,
};

pub(in crate::runtime) struct TestDesktop {
    original: HDESK,
    owned: HDESK,
}

/// Own the desktop outside a fresh UI thread. User32 may still retain
/// thread-local GUI resources after application HWND destruction, so this path
/// does not assume that such a thread can migrate back with SetThreadDesktop.
/// Actual thread exit, followed by CloseDesktop, is the cleanup boundary.
pub(crate) fn run(body: impl FnOnce() + Send + 'static) {
    // CreateDesktopW can open an existing desktop of the same name. Parallel
    // test threads on the same clock tick must receive different desktops.
    // SAFETY: CoCreateGuid returns a value and retains no caller resources.
    let id = unsafe { CoCreateGuid() }.unwrap().to_u128();
    let name: Vec<_> = format!("AnyRemote-Native-Thread-{id:032x}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    // SAFETY: new private desktop, expressly without DESKTOP_SWITCHDESKTOP.
    // The caller keeps its handle until the only fixture UI thread has exited.
    let owned = unsafe {
        CreateDesktopW(
            PCWSTR(name.as_ptr()),
            None,
            None,
            DESKTOP_CONTROL_FLAGS(0),
            DESKTOP_READOBJECTS.0
                | DESKTOP_WRITEOBJECTS.0
                | DESKTOP_CREATEWINDOW.0
                | DESKTOP_HOOKCONTROL.0,
            None,
        )
        .unwrap()
    };
    let desktop = owned.0 as usize;
    let thread = std::thread::Builder::new()
        .name("private-native-ui".into())
        .spawn(move || {
            // SAFETY: this fresh thread has created no HWNDs or hooks. The parent
            // retains the original desktop object through this thread's actual exit.
            unsafe { SetThreadDesktop(HDESK(desktop as *mut _)).unwrap() };
            body();
        });
    let outcome = match thread {
        Ok(thread) => thread.join(),
        Err(error) => {
            // SAFETY: thread creation failed, so no fixture can reference it.
            unsafe { CloseDesktop(owned).unwrap() };
            panic!("start private fixture UI thread: {error}");
        }
    };
    // SAFETY: the original join handle proves that thread and its GUI resources
    // have ended, even when the test panicked. No switch, retry or forced exit.
    unsafe { CloseDesktop(owned).unwrap() };
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
}
impl TestDesktop {
    pub(in crate::runtime) fn new() -> Self {
        // SAFETY: this exact isolated test child has not created any UI yet.
        let original = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() };
        let name: Vec<_> = format!("AnyRemote-Native-Test-{}", std::process::id())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: creates only a private desktop object. No SwitchDesktop,
        // visibility/activation or input call is made anywhere in this fixture.
        let owned = unsafe {
            CreateDesktopW(
                PCWSTR(name.as_ptr()),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                DESKTOP_READOBJECTS.0
                    | DESKTOP_WRITEOBJECTS.0
                    | DESKTOP_CREATEWINDOW.0
                    | DESKTOP_HOOKCONTROL.0,
                None,
            )
            .unwrap()
        };
        // SAFETY: only this fresh fixture thread is attached; its subsequent
        // WindowTracker opens the same private desktop, not the user's Default.
        if let Err(error) = unsafe { SetThreadDesktop(owned) } {
            // SAFETY: assignment failed, so no thread selected the owned handle.
            unsafe { CloseDesktop(owned).unwrap() };
            panic!("attach private catalog fixture desktop: {error}");
        }
        Self { original, owned }
    }
}
impl Drop for TestDesktop {
    fn drop(&mut self) {
        // SAFETY: declared before the fixture/Runtime, hence all test windows,
        // trackers and COM objects have been destroyed before this restoration.
        unsafe {
            SetThreadDesktop(self.original).unwrap();
            CloseDesktop(self.owned).unwrap();
        }
    }
}

pub(crate) fn isolated(exact: &str) -> bool {
    const CHILD: &str = "ANYREMOTE_NATIVE_DESKTOP_TEST_CHILD";
    // module_path! includes the binary crate; libtest's --exact names omit it.
    let exact = exact
        .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
        .unwrap_or(exact);
    if std::env::var(CHILD).as_deref() == Ok(exact) {
        return false;
    }
    let mut child = ProcessCommand::new(std::env::current_exe().unwrap())
        .args(["--exact", exact, "--include-ignored", "--nocapture"])
        .env(CHILD, exact)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000)
        .spawn()
        .unwrap();
    // SAFETY: wait only on this test's retained child handle, with a total limit.
    let waited = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 30_000) };
    if waited != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        panic!("isolated catalog actor test did not finish: {exact}");
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{exact}:\n{}\n{}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

/// Observe the actual delivery of a separate, unchanged own-window marker.
/// The fixture emits it on the same source thread as preceding location events.
pub(crate) fn location_marker(tracker: &WindowTracker, marker: &TrackedWindow) {
    event_marker(tracker, marker, Marker::Location);
}

/// Order the STATECHANGE hook after same-thread operations such as EnableWindow.
pub(crate) fn state_change_marker(tracker: &WindowTracker, marker: &TrackedWindow) {
    event_marker(tracker, marker, Marker::State);
}

#[derive(Debug)]
enum Marker {
    Location,
    State,
}

pub(crate) fn snapshot_before(
    tracker: &WindowTracker,
    target: &TrackedWindow,
    deadline: Instant,
) -> WindowSnapshot {
    loop {
        let observed = tracker.revision();
        match target.snapshot() {
            Ok(current) => return current,
            Err(anyremote_windows_control::Error::StateChanged) => {}
            Err(error) => panic!("fixture window: {error:?}"),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "fixture window did not settle");
        tracker.wait_for_change(observed, Some(remaining)).unwrap();
    }
}

fn event_marker(tracker: &WindowTracker, marker: &TrackedWindow, kind: Marker) {
    let event = match kind {
        Marker::Location => EVENT_OBJECT_LOCATIONCHANGE,
        Marker::State => EVENT_OBJECT_STATECHANGE,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let prior = snapshot_before(tracker, marker, deadline).input_revision;
    // SAFETY: notify only the fixture's unchanged hidden marker HWND. watch.rs
    // installs one hook per event type, so the marker uses the same source
    // thread AND event type as the preceding native operation. A successful
    // source snapshot alone is insufficient: polled fields can also advance
    // its input revision before the asynchronous hook notification arrives.
    // https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-setwineventhook
    unsafe { NotifyWinEvent(event, marker.hwnd(), OBJID_WINDOW.0, 0) };
    loop {
        let observed = tracker.revision();
        match marker.snapshot() {
            Ok(current) if current.input_revision > prior => return,
            Ok(_) | Err(anyremote_windows_control::Error::StateChanged) => {}
            Err(error) => panic!("marker identity lost: {error:?}"),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "own {kind:?} marker was not observed");
        tracker.wait_for_change(observed, Some(remaining)).unwrap();
    }
}
