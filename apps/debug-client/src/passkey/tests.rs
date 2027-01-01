use super::*;
use anyremote_windows_passkey::{OriginRule, Request};
use std::time::Duration;
use windows::Win32::{
    Foundation::{COLORREF, LPARAM, RECT, WPARAM},
    UI::WindowsAndMessaging::*,
};

const RP: &str = "passkey.example.com";
const ORIGIN: &str = "https://passkey.example.com";
const ADDRESS: &str = "192.0.2.1:4433";

fn request() -> Prepared {
    // A synthetic get for the reserved example.com domain. No credential ID
    // or identifying user data.
    let Request::Authenticate(request) = Request::parse(include_bytes!(
        "../../tests/fixtures/passkey-consent-get.cbor"
    ))
    .unwrap() else {
        panic!("expected assertion")
    };
    *request
}

fn policy() -> Policy {
    Policy::new(vec![OriginRule {
        origin: ORIGIN.into(),
        rp_id: RP.into(),
        allow_http_localhost: false,
    }])
    .unwrap()
}

fn binding() -> Binding {
    Binding {
        session_id: 11,
        connection_id: 12,
        grant_id: 13,
        operation_id: 1,
        request_sha256: request().summary().request_sha256,
    }
}

fn grant(policy: Policy) -> NativeGrant {
    NativeGrant::new(
        11,
        12,
        13,
        ADDRESS.parse().unwrap(),
        "ab".repeat(32),
        policy,
    )
    .unwrap()
}

#[test]
fn prompt_rejects_unbound_requests_before_creating_a_window() {
    let key = binding();
    let mut scope = grant(policy());
    for stale in [
        Binding {
            session_id: 2,
            ..key
        },
        Binding {
            connection_id: 2,
            ..key
        },
        Binding { grant_id: 2, ..key },
        Binding {
            operation_id: 0,
            ..key
        },
        Binding {
            request_sha256: [0; 32],
            ..key
        },
    ] {
        assert!(matches!(scope.begin(stale, request()), Err(Reject::Denied)));
    }
    let mut empty = grant(Policy::new(vec![]).unwrap());
    assert!(matches!(empty.begin(key, request()), Err(Reject::Denied)));
    assert!(
        NativeGrant::new(
            11,
            12,
            13,
            ADDRESS.parse().unwrap(),
            "untrusted label\n".into(),
            policy()
        )
        .is_err()
    );
    let slot = NativeSlot::acquire().unwrap();
    assert!(matches!(scope.begin(key, request()), Err(Reject::Denied)));
    drop(slot);
    assert!(matches!(scope.begin(key, request()), Err(Reject::Denied)));
}

#[tokio::test]
async fn cancellation_is_bound_to_an_exact_operation_and_releases_the_waiter() {
    let key = binding();
    let job = Arc::new(Job::new().unwrap());
    let mut scope = grant(policy());
    scope.active = Some((key, Some([4; 16]), job.clone()));
    scope.cancel(Binding {
        request_sha256: [0; 32],
        ..key
    });
    scope.cancel(Binding {
        grant_id: 14,
        ..key
    });
    assert!(!scope.cancel_by_remote_id([0; 16]));
    assert!(!job.revoked());
    let (_send, receive) = oneshot::channel();
    let pending = Pending {
        job: job.clone(),
        receive,
    };
    drop(scope);
    assert!(matches!(pending.result().await, Err(Reject::Cancelled)));
    assert!(job.revoked());

    let remote_job = Arc::new(Job::new().unwrap());
    let mut remote_scope = grant(policy());
    remote_scope.active = Some((key, Some([9; 16]), remote_job.clone()));
    assert!(remote_scope.cancel_by_remote_id([9; 16]));
    assert!(remote_job.revoked());
}

#[test]
fn owner_window_is_invisible_non_activating_and_pumps_messages_until_revoked_worker_exits() {
    thread::spawn(|| {
        // SAFETY: read-only query before creating our 0-alpha non-activating anchor.
        let fg_before = unsafe { GetForegroundWindow() };
        let owner = owner::Window::new().unwrap();
        let hwnd = owner.hwnd();

        // SAFETY: inspect only the private 1x1 0-alpha anchor created above.
        unsafe {
            assert!(IsWindow(Some(hwnd)).as_bool());
            assert!(IsWindowVisible(hwnd).as_bool());
            assert_eq!(
                GetForegroundWindow(),
                fg_before,
                "invisible passkey owner must never steal foreground focus"
            );
            let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
            assert!(ex.contains(WS_EX_LAYERED));
            assert!(ex.contains(WS_EX_TRANSPARENT));
            assert!(ex.contains(WS_EX_TOOLWINDOW));
            assert!(ex.contains(WS_EX_NOACTIVATE));
            assert!(ex.contains(WS_EX_TOPMOST));
            assert!(!ex.contains(WS_EX_APPWINDOW));

            let mut key = COLORREF(0);
            let mut alpha = 255u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
                .unwrap();
            assert_eq!(alpha, 0);
            assert!(flags.contains(LWA_ALPHA));

            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).unwrap();
            assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (1, 1));
        }

        // 1. Happy path: worker synchronously SendMessageW(WM_NULL)s the owner
        //    HWND (verifying live STA pumping) and returns Ok(42).
        let ok_job = Arc::new(Job::new().unwrap());
        let value = execute_with_owner(
            &owner,
            &ok_job,
            Instant::now() + Duration::from_secs(5),
            move |target| {
                // SAFETY: WM_NULL to live owner HWND serviced by execute_with_owner.
                unsafe {
                    let _ = SendMessageW(target, WM_NULL, Some(WPARAM(0)), Some(LPARAM(0)));
                }
                Ok(42u32)
            },
        )
        .unwrap();
        assert_eq!(value, 42);

        // 2. Revocation path: owner hides immediately, remains a live HWND until
        //    the delayed worker exits, and discards a late Ok result.
        let revoke_job = Arc::new(Job::new().unwrap());
        let revoker = revoke_job.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (revoked_tx, revoked_rx) = std::sync::mpsc::channel();
        let driver = thread::spawn(move || {
            entered_rx.recv().unwrap();
            revoker.revoke();
            let _ = revoked_tx.send(());
        });
        let worker_saw_live_hwnd = Arc::new(AtomicBool::new(false));
        let saw_flag = worker_saw_live_hwnd.clone();
        let outcome = execute_with_owner(
            &owner,
            &revoke_job,
            Instant::now() + Duration::from_secs(5),
            move |target| {
                let _ = entered_tx.send(());
                revoked_rx.recv().unwrap();
                thread::sleep(Duration::from_millis(50));
                // SAFETY: owner must stay alive until this worker returns.
                let still_alive = unsafe { IsWindow(Some(target)).as_bool() };
                saw_flag.store(still_alive, Ordering::Release);
                // SAFETY: owner continues pumping messages even after revoke.
                unsafe {
                    let _ = SendMessageW(target, WM_NULL, Some(WPARAM(0)), Some(LPARAM(0)));
                }
                Ok(99u32)
            },
        );
        driver.join().unwrap();
        assert!(matches!(outcome, Err(Reject::Cancelled)));
        assert!(worker_saw_live_hwnd.load(Ordering::Acquire));
        // SAFETY: owner hid itself once revoked.
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());

        // 3. Deadline expiry revokes cleanly without waiting indefinitely.
        let timeout_job = Arc::new(Job::new().unwrap());
        let started = Instant::now();
        let timed_out = execute_with_owner(
            &owner,
            &timeout_job,
            started + Duration::from_millis(60),
            move |_| {
                thread::sleep(Duration::from_millis(120));
                Ok(7u32)
            },
        );
        assert!(matches!(timed_out, Err(Reject::Cancelled)));
        assert!(timeout_job.revoked());

        drop(owner);
        // SAFETY: Drop destroys the owner HWND cleanly on its STA thread.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
    })
    .join()
    .unwrap();
}

#[test]
#[ignore = "run only in a dedicated Windows VM, on a private non-input desktop"]
fn isolated_owner_window_stays_invisible_services_messages_and_cleans_up_on_revocation() {
    use std::{os::windows::process::CommandExt, process::Command};
    use windows::{
        Win32::{
            Foundation::WAIT_OBJECT_0,
            System::{StationsAndDesktops::*, Threading::WaitForSingleObject},
        },
        core::HSTRING,
    };
    assert!(std::env::var_os("ANYREMOTE_PASSKEY_PRIVATE_TEST").is_some());
    const PARENT: &str = "ANYREMOTE_PASSKEY_DESKTOP_TEST_PID";
    let parent = std::env::var(PARENT)
        .ok()
        .map(|s| s.parse::<u32>().unwrap());
    let name = HSTRING::from(format!(
        "AnyRemotePasskeyTest-{}",
        parent.unwrap_or_else(std::process::id)
    ));
    if parent.is_none() {
        let owned = thread::spawn(move || {
            // SAFETY: create a unique desktop on a short-lived thread; it is
            // never switched to, and our parent retains its handle.
            unsafe {
                CreateDesktopW(
                    &name,
                    None,
                    None,
                    DESKTOP_CONTROL_FLAGS(0),
                    0x1000_0000,
                    None,
                )
                .unwrap()
                .0 as usize
            }
        })
        .join()
        .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "passkey::tests::isolated_owner_window_stays_invisible_services_messages_and_cleans_up_on_revocation",
                "--nocapture",
            ])
            .env(PARENT, std::process::id().to_string())
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap();
        // SAFETY: owned process handle is valid until wait returns.
        if unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 15_000) } != WAIT_OBJECT_0 {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        // SAFETY: all native COM/owner threads exited with the child.
        unsafe {
            CloseDesktop(HDESK(owned as *mut _)).unwrap();
        }
        assert!(status.success());
        return;
    }
    // SAFETY: the isolated child joins only the desktop created by this test.
    unsafe {
        let desktop = OpenDesktopW(&name, DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000).unwrap();
        SetThreadDesktop(desktop).unwrap();
    }
    let job = Arc::new(Job::new().unwrap());
    let controller = job.clone();
    let owner = owner::Window::new().unwrap();
    let hwnd = owner.hwnd();
    let driver = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        controller.revoke();
    });
    let start = Instant::now();
    let result = execute_with_owner(
        &owner,
        &job,
        start + Duration::from_secs(6),
        move |target| {
            // SAFETY: verifies STA pump on the isolated desktop.
            unsafe {
                let _ = SendMessageW(target, WM_NULL, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            thread::sleep(Duration::from_millis(120));
            Ok(())
        },
    );
    driver.join().unwrap();
    assert!(matches!(result, Err(Reject::Cancelled)));
    drop(owner);
    assert!(start.elapsed() < Duration::from_secs(5));
    // SAFETY: IsWindow only checks whether our retired local HWND remains.
    assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
}
