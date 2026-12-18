use super::*;
use anyremote_windows_passkey::{OriginRule, Request};
use std::time::Duration;

const RP: &str = "passkey.example.com";
const ORIGIN: &str = "https://passkey.example.com";
const ADDRESS: &str = "192.0.2.1:4433";
fn request() -> Prepared {
    // A synthetic get for the reserved example.com domain. No credential ID
    // or identifying user data. The local fixture never allows the ceremony.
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
#[ignore = "run only in a dedicated Windows VM, on a private non-input desktop"]
fn isolated_consent_displays_verified_identity_defaults_to_denial_and_closes_on_revocation() {
    use std::{os::windows::process::CommandExt, process::Command};
    use windows::{
        Win32::{
            Foundation::{LPARAM, WAIT_OBJECT_0, WPARAM},
            System::{StationsAndDesktops::*, Threading::WaitForSingleObject},
            UI::{Input::KeyboardAndMouse::VK_RETURN, WindowsAndMessaging::*},
        },
        core::{HSTRING, w},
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
        let mut child=Command::new(std::env::current_exe().unwrap()).args(["--ignored","--exact","passkey::tests::isolated_consent_displays_verified_identity_defaults_to_denial_and_closes_on_revocation","--nocapture"]).env(PARENT,std::process::id().to_string()).creation_flags(0x0800_0000).spawn().unwrap();
        // SAFETY: owned process handle is valid until wait returns.
        if unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 15_000) } != WAIT_OBJECT_0 {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        // SAFETY: all native dialog/COM threads exited with the child. Our
        // master test process was never attached to the desktop.
        unsafe {
            CloseDesktop(HDESK(owned as *mut _)).unwrap();
        }
        assert!(status.success());
        return;
    }
    // SAFETY: the isolated child joins only the desktop created by this test.
    // Windows releases its desktop/COM thread references at process exit.
    unsafe {
        let desktop = OpenDesktopW(&name, DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000).unwrap();
        SetThreadDesktop(desktop).unwrap();
    }
    for revoke in [false, true] {
        let job = Arc::new(Job::new().unwrap());
        let controller = job.clone();
        let peer = Peer {
            address: ADDRESS.parse().unwrap(),
            fingerprint: "ab".repeat(32),
        };
        let request = request();
        let ui = dialog::Window::new(&peer, request.summary()).unwrap();
        let hwnd = ui.hwnd();
        // SAFETY: inspect only the HWND we just constructed on this thread's private desktop.
        unsafe {
            let mut title = [0; 128];
            let n = GetWindowTextW(hwnd, &mut title);
            assert_eq!(
                String::from_utf16_lossy(&title[..n as usize]),
                "AnyRemote · 通行密钥"
            );
            assert!(IsWindowVisible(hwnd).as_bool(), "consent window is hidden");
            let default = SendMessageW(hwnd, DM_GETDEFID, None, None);
            assert_eq!(default.0 as u16, IDCANCEL.0 as u16);
            let mut details = [0u16; 1024];
            let edit = GetDlgItem(Some(hwnd), 103).unwrap();
            let n = SendMessageW(
                edit,
                WM_GETTEXT,
                Some(WPARAM(details.len())),
                Some(LPARAM(details.as_mut_ptr() as isize)),
            )
            .0 as usize;
            let details = String::from_utf16_lossy(&details[..n]);
            assert!(
                details.contains(ADDRESS)
                    && details.contains(RP)
                    && details.contains(ORIGIN)
                    && details.contains(&peer.fingerprint)
            );
            assert_ne!(
                FindWindowExW(
                    Some(hwnd),
                    None,
                    w!("Static"),
                    w!("允许远端请求使用本机通行密钥？")
                )
                .unwrap(),
                HWND::default()
            );
            if !revoke {
                let cancel = GetDlgItem(Some(hwnd), IDCANCEL.0).unwrap();
                PostMessageW(
                    Some(cancel),
                    WM_KEYDOWN,
                    WPARAM(VK_RETURN.0.into()),
                    LPARAM(1),
                )
                .unwrap();
                PostMessageW(
                    Some(cancel),
                    WM_KEYUP,
                    WPARAM(VK_RETURN.0.into()),
                    LPARAM(1),
                )
                .unwrap();
            }
        }
        let driver = revoke.then(|| {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                controller.revoke();
            })
        });
        let start = Instant::now();
        assert!(matches!(
            execute_with_consent(
                &ui,
                &job,
                &policy(),
                binding(),
                request,
                start + Duration::from_secs(6)
            ),
            Err(Reject::Cancelled)
        ));
        if let Some(driver) = driver {
            driver.join().unwrap();
        }
        drop(ui);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "waited for deadline instead of user or revocation"
        );
        // SAFETY: IsWindow only checks whether our retired local HWND remains.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert!(
            job.native.lock().unwrap().is_none(),
            "system authenticator was prepared"
        );
    }
}
