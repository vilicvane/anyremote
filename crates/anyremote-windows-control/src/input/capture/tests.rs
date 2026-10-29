use super::*;
use crate::WindowTracker;
use windows::{
    Win32::{
        Foundation::{LPARAM, LRESULT, WPARAM},
        System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

struct IsolatedDesktop {
    original: HDESK,
    isolated: HDESK,
}

impl IsolatedDesktop {
    fn new(suffix: &str) -> Self {
        // SAFETY: Called on a fresh test thread or after its own windows have
        // been destroyed. These desktops are never activated or sent input.
        unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteCaptureIdentity-{}-{}-{suffix}",
                std::process::id(),
                GetCurrentThreadId()
            )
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
            )
            .unwrap();
            let desktop = Self { original, isolated };
            SetThreadDesktop(isolated).unwrap();
            desktop
        }
    }
}

impl Drop for IsolatedDesktop {
    fn drop(&mut self) {
        // SAFETY: Test windows/observers are destroyed before this guard. No
        // SwitchDesktop or input injection occurs, including during cleanup.
        unsafe {
            let _ = SetThreadDesktop(self.original);
            let _ = CloseDesktop(self.isolated);
        }
    }
}

struct TestWindow(HWND);

impl TestWindow {
    fn new(message_only: bool) -> Self {
        // SAFETY: STATIC is a system class. Both the hidden ordinary window and
        // message-only helper belong only to this inactive desktop's test thread.
        Self(
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("AnyRemote isolated capture identity"),
                    WS_POPUP,
                    0,
                    0,
                    10,
                    10,
                    message_only.then_some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .unwrap(),
        )
    }

    fn capture(&self) {
        // SAFETY: Capture is limited to this private desktop thread's own HWND.
        // No physical or injected mouse event is produced.
        unsafe {
            SetCapture(self.0);
            assert_eq!(GetCapture(), self.0);
        }
    }

    fn child(parent: HWND) -> Self {
        // SAFETY: The parent belongs to this test's inactive desktop. The
        // system STATIC class creates a hidden child on the calling UI thread.
        Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("AnyRemote capture child"),
                WS_CHILD,
                0,
                0,
                5,
                5,
                Some(parent),
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        // SAFETY: This creating thread owns the private test HWND.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn isolated<T: Send + 'static>(test: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(move || {
        let _desktop = IsolatedDesktop::new("first");
        test()
    })
    .join()
    .expect("private capture identity test panicked")
}

// A different UI thread pumps the hidden parent so native cross-thread child
// creation/destruction can deliver their synchronous parent notifications.
struct PumpedRoot {
    hwnd: HWND,
    thread_id: u32,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PumpedRoot {
    fn new() -> Self {
        // SAFETY: Borrow this test's desktop while its owning guard remains live.
        let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() }.0 as usize;
        let (ready, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: A fresh test thread joins only the never-activated desktop.
            unsafe { SetThreadDesktop(HDESK(desktop as _)).unwrap() };
            let window = TestWindow::new(false);
            // SAFETY: Read this helper thread's own native identifier.
            ready
                .send((window.0.0 as usize, unsafe { GetCurrentThreadId() }))
                .unwrap();
            // SAFETY: Dispatch only this private test thread's messages. WM_QUIT
            // sent by the guard ends the loop before its window is destroyed.
            unsafe {
                let mut message = MSG::default();
                loop {
                    let result = GetMessageW(&mut message, None, 0, 0).0;
                    assert_ne!(result, -1);
                    if result == 0 {
                        break;
                    }
                    DispatchMessageW(&message);
                }
            }
        });
        let (hwnd, thread_id) = receive.recv().unwrap();
        Self {
            hwnd: HWND(hwnd as _),
            thread_id,
            worker: Some(worker),
        }
    }
}

impl Drop for PumpedRoot {
    fn drop(&mut self) {
        // SAFETY: This guard owns the live private helper thread. No host UI
        // or native input receives a message; the helper pumps until WM_QUIT.
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)).unwrap() };
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn cross_thread_child_retains_its_own_capture_after_both_source_windows_end() {
    isolated(|| {
        let root = PumpedRoot::new();
        let tracker = WindowTracker::new().unwrap();
        let child = TestWindow::child(root.hwnd);
        let tracked = tracker.track(root.hwnd).unwrap();
        let origin = PointerOrigin::from_hit(tracked, child.0).unwrap();
        assert_ne!(origin.thread_id(), root.thread_id);
        // SAFETY: The child was created on this private test UI thread.
        assert_eq!(origin.thread_id(), unsafe { GetCurrentThreadId() });
        assert_eq!(origin.validate_hit().unwrap(), child.0);
        let helper = TestWindow::new(true);
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        drop(child);
        drop(root);
        drop(tracker);
        assert!(origin.validate_hit().is_err());
        assert_eq!(origin.cleanup_hit().unwrap(), None);
        assert_eq!(origin.capture().unwrap(), Some(helper.0));
        assert!(capture.validate_current().unwrap());
        // SAFETY: Release only this inactive thread's own capture.
        unsafe { ReleaseCapture().unwrap() };
        assert_eq!(origin.capture().unwrap(), None);
    });
}

#[test]
fn child_cookie_loss_forbids_source_messages_without_losing_capture_observation() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let root = TestWindow::new(false);
        let child = TestWindow::child(root.0);
        let origin = PointerOrigin::from_hit(tracker.track(root.0).unwrap(), child.0).unwrap();
        let helper = TestWindow::new(true);
        helper.capture();
        let property = origin.0.hit.property.clone();
        let cookie = origin.0.hit.cookie;
        // SAFETY: Change only this private fixture's exact source cookie.
        unsafe { RemovePropW(child.0, PCWSTR(property.as_ptr())).unwrap() };
        assert!(matches!(origin.validate_hit(), Err(Error::StaleTarget)));
        // SAFETY: An observed loss remains stale even if the old value returns.
        unsafe {
            SetPropW(
                child.0,
                PCWSTR(property.as_ptr()),
                Some(HANDLE(cookie as _)),
            )
            .unwrap()
        };
        assert!(matches!(origin.cleanup_hit(), Err(Error::StaleTarget)));
        assert_eq!(origin.capture().unwrap(), Some(helper.0));
        let capture = origin.bind_capture(helper.0).unwrap();
        assert!(capture.validate_current().unwrap());
        drop(capture);
        drop(origin);
        // SAFETY: A stale source destructor must leave the replaced property.
        unsafe {
            assert_eq!(
                GetPropW(child.0, PCWSTR(property.as_ptr())).0 as usize,
                cookie
            );
            RemovePropW(child.0, PCWSTR(property.as_ptr())).unwrap();
            ReleaseCapture().unwrap();
        }
    });
}

#[test]
fn hit_must_remain_a_descendant_of_the_authorized_root_before_down() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let root = TestWindow::new(false);
        let other = TestWindow::new(false);
        let message = TestWindow::new(true);
        let tracked = tracker.track(root.0).unwrap();
        for foreign in [other.0, message.0] {
            assert!(matches!(
                PointerOrigin::from_hit(tracked.clone(), foreign),
                Err(Error::OutsideTarget)
            ));
        }
        let child = TestWindow::child(root.0);
        let origin = PointerOrigin::from_hit(tracked, child.0).unwrap();
        // SAFETY: Reparent only this inactive test thread's private child.
        unsafe { SetParent(child.0, Some(other.0)).unwrap() };
        assert!(matches!(origin.validate_hit(), Err(Error::OutsideTarget)));
        // Cleanup still identifies the same source; it grants no new DOWN.
        assert_eq!(origin.cleanup_hit().unwrap(), Some(child.0));
    });
}

#[test]
fn stale_capture_destination_cannot_block_cleanup_after_retained_capture_ends() {
    unsafe extern "system" fn collect_capture_marker(
        _hwnd: HWND,
        name: PCWSTR,
        _value: HANDLE,
        context: usize,
    ) -> windows::core::BOOL {
        if name.0 as usize > u16::MAX as usize {
            // SAFETY: EnumPropsEx supplies the property string for this call;
            // context borrows the live vector passed to the synchronous API.
            unsafe {
                if let Ok(name) = name.to_string()
                    && name.contains(".capture.")
                {
                    let properties = &mut *(context as *mut Vec<Vec<u16>>);
                    properties.push(name.encode_utf16().chain(Some(0)).collect());
                }
            }
        }
        true.into()
    }
    unsafe extern "system" fn ignore_cancel(
        hwnd: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_CANCELMODE {
            return LRESULT(0);
        }
        // SAFETY: Forward the private test window's other value-only messages.
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let root = TestWindow::new(false);
        let origin = PointerOrigin::new(tracker.track(root.0).unwrap()).unwrap();
        let helper = TestWindow::new(true);
        // SAFETY: Subclass only this thread's private helper, whose lifetime is
        // shorter than this static callback. No host UI receives messages.
        unsafe {
            SetWindowLongPtrW(helper.0, GWLP_WNDPROC, ignore_cancel as *const () as isize);
        }
        helper.capture();
        let mut gesture = super::super::gesture::DesktopGesture::default();
        let origins = std::slice::from_ref(&origin);
        assert!(matches!(
            gesture.cancel(origins),
            Err(Error::CleanupPending)
        ));
        // Cleanup binds its own reserved identity. Enumerate this private
        // helper's sole marker, rather than creating a separate routing lease.
        let mut properties = Vec::<Vec<u16>>::new();
        // SAFETY: The synchronous callback borrows properties; enumeration and
        // removal touch only this test-owned window's capture marker.
        unsafe {
            EnumPropsExW(
                helper.0,
                Some(collect_capture_marker),
                LPARAM((&mut properties as *mut Vec<Vec<u16>>) as isize),
            );
        }
        assert_eq!(properties.len(), 1);
        // SAFETY: The exact enumerated marker still belongs to this private HWND.
        unsafe { RemovePropW(helper.0, PCWSTR(properties[0].as_ptr())).unwrap() };
        assert!(matches!(gesture.cancel(origins), Err(Error::StaleTarget)));
        assert!(matches!(gesture.cancel(origins), Err(Error::StaleTarget)));
        // SAFETY: Native completion is independent of the lost destination cookie.
        unsafe { ReleaseCapture().unwrap() };
        gesture.cancel(origins).unwrap();
    });
}

#[test]
fn destruction_ends_stale_message_recipients_without_restoring_input_authority() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let root = TestWindow::new(false);
        let child = TestWindow::child(root.0);
        let origin = PointerOrigin::from_hit(tracker.track(root.0).unwrap(), child.0).unwrap();
        let helper = TestWindow::new(true);
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        // SAFETY: Remove only these private test windows' exact source/capture
        // markers to observe a stale identity before destroying either window.
        unsafe {
            RemovePropW(child.0, PCWSTR(origin.0.hit.property.as_ptr())).unwrap();
            RemovePropW(helper.0, PCWSTR(capture.0.marker.property.as_ptr())).unwrap();
        }
        assert!(matches!(origin.cleanup_hit(), Err(Error::StaleTarget)));
        assert!(matches!(capture.exists(), Err(Error::StaleTarget)));
        drop(child);
        drop(helper);
        assert!(
            origin.0.alive().unwrap(),
            "the original UI thread is still live"
        );
        assert_eq!(origin.cleanup_hit().unwrap(), None);
        assert!(!capture.exists().unwrap());
        assert!(matches!(
            capture.validate_current(),
            Err(Error::StaleTarget)
        ));
        assert!(matches!(origin.validate_hit(), Err(Error::StaleTarget)));
        let successor = TestWindow::new(true);
        successor.capture();
        assert!(
            origin
                .bind_capture(successor.0)
                .unwrap()
                .validate_current()
                .unwrap()
        );
        // Whether USER reuses the old HWND or not, the stale lease never
        // reacquires authority after the lifetime-only completion observation.
        assert!(matches!(
            capture.validate_current(),
            Err(Error::StaleTarget)
        ));
        assert!(!matches!(capture.exists(), Ok(true)));
    });
}

#[test]
fn failed_first_origin_does_not_starve_another_threads_cancellation() {
    thread_local! {
        static MODES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    unsafe extern "system" fn count_mode(
        hwnd: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_CANCELMODE {
            MODES.with(|count| count.set(count.get() + 1));
        }
        // SAFETY: Standard forwarding for this inactive test thread's window.
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }
    isolated(|| {
        let first_root = PumpedRoot::new();
        let tracker = WindowTracker::new().unwrap();
        let first = PointerOrigin::new(tracker.track(first_root.hwnd).unwrap()).unwrap();
        let second_root = TestWindow::new(false);
        let second = PointerOrigin::new(tracker.track(second_root.0).unwrap()).unwrap();
        assert!(!first.same_thread(&second));
        // SAFETY: Simulate identity loss only for the first private origin;
        // instrument only the second window, owned by this calling test thread.
        unsafe {
            RemovePropW(first_root.hwnd, PCWSTR(first.0.hit.property.as_ptr())).unwrap();
            assert_ne!(
                SetWindowLongPtrW(
                    second_root.0,
                    GWLP_WNDPROC,
                    count_mode as *const () as isize
                ),
                0
            );
        }
        assert!(matches!(first.validate_hit(), Err(Error::StaleTarget)));
        let mut gesture = super::super::gesture::DesktopGesture::default();
        let origins = [first, second];
        assert!(matches!(gesture.cancel(&origins), Err(Error::StaleTarget)));
        assert_eq!(MODES.with(std::cell::Cell::get), 1);
        gesture.cancel(&origins).unwrap();
        assert_eq!(MODES.with(std::cell::Cell::get), 1);
    });
}

#[test]
fn message_only_capture_survives_origin_window_and_observer_shutdown() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let helper = TestWindow::new(true);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        assert!(matches!(
            tracker.track(helper.0),
            Err(Error::InvalidTarget(_))
        ));
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        assert_eq!(capture.hwnd(), helper.0);
        assert_eq!(capture.thread_id(), origin.thread_id());
        drop(window);
        drop(tracker);
        assert!(origin.window().validate().is_err());
        assert_eq!(origin.capture().unwrap(), Some(helper.0));
        assert!(capture.validate_current().unwrap());
        // SAFETY: This releases only the inactive test thread's own capture.
        unsafe { ReleaseCapture().unwrap() };
        assert_eq!(origin.capture().unwrap(), None);
        assert!(!capture.validate_current().unwrap());
    });
}

#[test]
fn noncurrent_handle_cannot_acquire_capture_authority() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let helper = TestWindow::new(true);
        let other = TestWindow::new(true);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        assert!(matches!(
            origin.bind_capture(helper.0),
            Err(Error::StateChanged)
        ));
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        assert!(matches!(
            origin.bind_capture(other.0),
            Err(Error::StateChanged)
        ));
        other.capture();
        assert!(!capture.validate_current().unwrap());
        assert!(
            origin
                .bind_capture(other.0)
                .unwrap()
                .validate_current()
                .unwrap()
        );
    });
}

#[test]
fn destroyed_capture_is_clear_only_after_the_retained_thread_confirms_it() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        let helper = TestWindow::new(true);
        helper.capture();
        // Preserve a real first native observation, then deterministically
        // destroy its HWND at the boundary before the owner-identity query.
        let observed = origin.0.query_capture().unwrap();
        assert_eq!(observed, Some(helper.0));
        drop(helper);
        assert_eq!(origin.validate_observed_capture(observed).unwrap(), None);
    });
}

#[test]
fn destroyed_old_capture_does_not_hide_a_live_successor() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        let first = TestWindow::new(true);
        // Create the successor before destruction so HWND recycling cannot
        // make this native handoff test depend on allocator timing.
        let second = TestWindow::new(true);
        first.capture();
        let observed = origin.0.query_capture().unwrap();
        assert_eq!(observed, Some(first.0));
        drop(first);
        second.capture();
        assert!(matches!(
            origin.validate_observed_capture(observed),
            Err(Error::StateChanged)
        ));
        assert_eq!(origin.capture().unwrap(), Some(second.0));
        assert!(
            origin
                .bind_capture(second.0)
                .unwrap()
                .validate_current()
                .unwrap()
        );
    });
}

#[test]
fn attached_parent_capture_never_grants_a_child_origin_foreign_thread_authority() {
    unsafe extern "system" fn parent_capture(
        hwnd: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_APP {
            // SAFETY: The callback runs on this inactive desktop's parent thread.
            unsafe { SetCapture(hwnd) };
            return LRESULT(1);
        }
        if message == WM_APP + 1 {
            // SAFETY: Release only the private parent thread's own capture.
            return LRESULT(isize::from(unsafe { ReleaseCapture() }.is_ok()));
        }
        // SAFETY: Standard forwarding of this test-owned window's messages.
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }
    isolated(|| {
        let root = PumpedRoot::new();
        let tracker = WindowTracker::new().unwrap();
        let child = TestWindow::child(root.hwnd);
        let origin = PointerOrigin::from_hit(tracker.track(root.hwnd).unwrap(), child.0).unwrap();
        child.capture();
        // SAFETY: Subclass and synchronously signal only the pumping private
        // parent thread; no host HWND, foreground change or input is involved.
        unsafe {
            assert_ne!(
                SetWindowLongPtrW(
                    root.hwnd,
                    GWLP_WNDPROC,
                    parent_capture as *const () as isize
                ),
                0
            );
            assert_eq!(SendMessageW(root.hwnd, WM_APP, None, None), LRESULT(1));
        }
        assert_eq!(origin.0.query_capture().unwrap(), Some(root.hwnd));
        assert!(matches!(origin.capture(), Err(Error::CleanupPending)));
        assert!(matches!(
            origin.bind_capture(root.hwnd),
            Err(Error::CleanupPending)
        ));
        assert_eq!(
            // SAFETY: The same private parent ends capture through its callback.
            unsafe { SendMessageW(root.hwnd, WM_APP + 1, None, None) },
            LRESULT(1)
        );
        assert_eq!(origin.capture().unwrap(), None);
    });
}

#[test]
fn same_process_different_ui_thread_cannot_supply_capture_authority() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        // SAFETY: Borrow the test's CreateDesktop handle, which permits window
        // creation; the tracker's separate observer handle intentionally does not.
        let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() }.0 as usize;
        let (ready, receive) = std::sync::mpsc::channel();
        let (stop, stopped) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: This fresh helper thread attaches only to the retained,
            // inactive test desktop before creating its private message window.
            let original = unsafe {
                let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
                SetThreadDesktop(HDESK(desktop as _)).unwrap();
                original
            };
            let helper = TestWindow::new(true);
            helper.capture();
            ready.send(helper.0.0 as usize).unwrap();
            let _ = stopped.recv();
            drop(helper);
            // SAFETY: The test helper window is gone before restoring the thread.
            unsafe { SetThreadDesktop(original).unwrap() };
        });
        let foreign = HWND(receive.recv().unwrap() as _);
        let result = origin.bind_capture(foreign);
        let _ = stop.send(());
        worker.join().unwrap();
        assert!(matches!(result, Err(Error::StateChanged)));
    });
}

#[test]
fn observed_cookie_loss_is_permanent_and_drop_preserves_a_replacement() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let helper = TestWindow::new(true);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        let property = capture.0.marker.property.clone();
        let cookie = capture.0.marker.cookie;
        // SAFETY: Deliberately mutate only this test-owned HWND's exact marker.
        unsafe { RemovePropW(helper.0, PCWSTR(property.as_ptr())).unwrap() };
        assert!(matches!(
            capture.validate_current(),
            Err(Error::StaleTarget)
        ));
        // SAFETY: Restoring the old cookie must never resurrect an observed loss.
        unsafe {
            SetPropW(
                helper.0,
                PCWSTR(property.as_ptr()),
                Some(HANDLE(cookie as _)),
            )
            .unwrap();
        }
        assert!(matches!(
            capture.validate_current(),
            Err(Error::StaleTarget)
        ));
        // SAFETY: Simulate a later marker owner, which this lease must not remove.
        unsafe {
            SetPropW(
                helper.0,
                PCWSTR(property.as_ptr()),
                Some(HANDLE((cookie + 1) as _)),
            )
            .unwrap();
        }
        drop(capture);
        // SAFETY: Query and clean up only the deliberately replaced test marker.
        unsafe {
            assert_eq!(
                GetPropW(helper.0, PCWSTR(property.as_ptr())).0 as usize,
                cookie + 1
            );
            RemovePropW(helper.0, PCWSTR(property.as_ptr())).unwrap();
        }
    });
}

#[test]
fn clones_retain_the_cookie_until_last_drop_without_cancelling_capture() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let helper = TestWindow::new(true);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        let other = capture.clone();
        let property = capture.0.marker.property.clone();
        drop(capture);
        assert!(other.validate_current().unwrap());
        drop(other);
        // SAFETY: Read only this inactive thread's test window and capture state.
        unsafe {
            assert!(GetPropW(helper.0, PCWSTR(property.as_ptr())).0.is_null());
            assert_eq!(GetCapture(), helper.0);
        }
    });
}

#[test]
fn retained_origin_rejects_a_different_desktop_on_the_same_live_thread() {
    isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        drop(window);
        drop(tracker);
        let _other_desktop = IsolatedDesktop::new("second");
        assert!(matches!(origin.capture(), Err(Error::WrongDesktop)));
    });
}

#[test]
fn exited_original_thread_cannot_be_replaced_by_a_numeric_thread_id() {
    let (origin, capture) = isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let helper = TestWindow::new(true);
        let origin = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        helper.capture();
        let capture = origin.bind_capture(helper.0).unwrap();
        (origin, capture)
    });
    assert_eq!(origin.capture().unwrap(), None);
    assert!(!capture.validate_current().unwrap());
}

#[test]
fn origin_thread_equality_uses_the_retained_object_across_separate_handles() {
    let ended = isolated(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let tracked = tracker.track(window.0).unwrap();
        let first = PointerOrigin::new(tracked.clone()).unwrap();
        let second = PointerOrigin::new(tracked).unwrap();
        assert!(first.same_thread(&second));
        first
    });
    assert!(ended.same_thread(&ended.clone()));
    isolated(move || {
        let tracker = WindowTracker::new().unwrap();
        let window = TestWindow::new(false);
        let next = PointerOrigin::new(tracker.track(window.0).unwrap()).unwrap();
        assert!(!ended.same_thread(&next));
    });
}
