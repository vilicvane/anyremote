use super::*;
use crate::remote::{RemoteConfig, RemoteSession};
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        System::{
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            StationsAndDesktops::*,
            Threading::{GetCurrentThreadId, OpenThread, THREAD_SYNCHRONIZE, WaitForSingleObject},
        },
        UI::{Shell::DROPFILES, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

fn grant(window: u64, attachment: u64) -> Grant {
    Grant {
        key: Key {
            session: 1,
            connection: 2,
            window,
        },
        attachment,
        title: "测试文档".into(),
    }
}

#[test]
fn changing_attachment_or_regranting_same_id_cannot_reuse_consent() {
    let mut state = State::default();
    let initial = grant(3, 4);
    state.update(Some(initial.clone()));
    let prompt = state.begin(1, initial.key, None).unwrap();
    assert!(state.begin(1, initial.key, None).is_none());
    assert!(state.owns(&prompt));
    state.update(Some(Grant {
        title: "新标题".into(),
        ..initial.clone()
    }));
    assert!(state.owns(&prompt));
    state.update(Some(grant(3, 5)));
    assert!(!state.owns(&prompt));
    state.update(Some(initial.clone()));
    assert!(!state.owns(&prompt));
    let next = state.begin(2, initial.key, Some([40, 50])).unwrap();
    state.retire(1);
    assert!(state.owns(&next));
    state.update(None);
    assert!(!state.owns(&next));
}

fn hdrop(names: &[&str]) -> HDROP {
    let paths = names
        .iter()
        .flat_map(|s| s.encode_utf16().chain(Some(0)))
        .chain(Some(0))
        .collect::<Vec<_>>();
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    // SAFETY: allocate and populate a complete, aligned Shell DROPFILES payload.
    // Its only owner transfers the handle either to Files or through WM_DROPFILES.
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE, size_of::<DROPFILES>() + paths.len() * 2).unwrap();
        let ptr = GlobalLock(block).cast::<DROPFILES>();
        assert!(!ptr.is_null());
        ptr.write(header);
        std::ptr::copy_nonoverlapping(paths.as_ptr(), ptr.add(1).cast::<u16>(), paths.len());
        let _ = GlobalUnlock(block);
        HDROP(block.0)
    }
}
#[test]
fn shell_drop_payload_preserves_unicode_and_bounds_the_batch() {
    assert_eq!(
        Files(hdrop(&[r"C:\资料\一.txt", r"C:\第二份.txt"]))
            .paths()
            .unwrap(),
        [
            PathBuf::from(r"C:\资料\一.txt"),
            PathBuf::from(r"C:\第二份.txt")
        ]
    );
    assert!(
        Files(hdrop(&vec![
            r"C:\a";
            anyremote_session::exchange::MAX_FILES + 1
        ]))
        .paths()
        .is_err()
    );
}

fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        // SAFETY: service only HWND messages delivered to this test's private desktop
        // and thread, including cross-thread owner messages from its real dialog.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if let Some(value) = f() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "private file drop dialog did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn native_surface_drop_requires_consent_and_revocation_dismisses_the_private_dialog() {
    use std::{os::windows::process::CommandExt, process::Command};
    const PARENT: &str = "ANYREMOTE_DROP_TEST_PRIVATE_PARENT";
    let owner = std::env::var(PARENT)
        .ok()
        .map(|value| value.parse::<u32>().unwrap());
    let name = format!(
        "AnyRemoteDropTest-{}\0",
        owner.unwrap_or_else(std::process::id)
    )
    .encode_utf16()
    .collect::<Vec<_>>();
    if owner.is_none() {
        // TSF retains its CiceroUIWndFrame windows after the last task dialog
        // exits. Give this private desktop a child process so those Windows-owned
        // threads finish before we close the last desktop handle.
        // SAFETY: this unique desktop is never made the input desktop.
        let private = unsafe {
            CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x1000_0000,
                None,
            )
        }
        .unwrap();
        let status=Command::new(std::env::current_exe().unwrap())
            .args(["--exact","remote::file_drop::tests::native_surface_drop_requires_consent_and_revocation_dismisses_the_private_dialog","--nocapture"])
            .env(PARENT,std::process::id().to_string()).creation_flags(0x0800_0000).status().unwrap();
        // SAFETY: the parent never bound a thread to the handle and the child exited.
        unsafe { CloseDesktop(private) }.unwrap();
        assert!(status.success());
        return;
    }
    let session = RemoteSession::new(
        RemoteConfig {
            address: "127.0.0.1:24946".parse().unwrap(),
            identity: PathBuf::new(),
            software: true,
            backend_id: "private".into(),
            name: "private".into(),
            temporary: false,
            appearance: Default::default(),
            mapped_tray_icons: Vec::new(),
            ignored_auto_map_apps: Vec::new(),
            allow_audio: true,
            allow_microphone: true,
        },
        crate::remote::Attempt(1),
        None,
        |_| {},
        |_, _| {},
        |_| {},
    );
    let obs = &session.observer;
    let grant = grant(3, 4);
    obs.observed
        .lock()
        .unwrap()
        .file_drop
        .update(Some(grant.clone()));
    // SAFETY: this new test thread owns no HWNDs or COM apartment. No call to
    // SwitchDesktop occurs. All test windows and confirmations stay off screen.
    unsafe {
        let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
        let private = OpenDesktopW(
            PCWSTR(name.as_ptr()),
            DESKTOP_CONTROL_FLAGS(0),
            false,
            0x1000_0000,
        )
        .unwrap();
        SetThreadDesktop(private).unwrap();
        let root = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("AnyRemote drop fixture"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            320,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let child = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("video"),
            WS_CHILD,
            0,
            0,
            320,
            200,
            Some(root),
            None,
            None,
            None,
        )
        .unwrap();
        let other = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("parked"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            320,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        bind(root.0 as isize, Some(grant.key), obs);
        bind(
            other.0 as isize,
            Some(Key {
                window: 5,
                ..grant.key
            }),
            obs,
        );
        for accepted in [root, child] {
            assert_ne!(
                GetWindowLongW(accepted, GWL_EXSTYLE) as u32 & WS_EX_ACCEPTFILES.0,
                0
            );
        }
        assert_eq!(
            GetWindowLongW(other, GWL_EXSTYLE) as u32 & WS_EX_ACCEPTFILES.0,
            0
        );
        let drop_into = |target| {
            SendMessageW(
                target,
                WM_DROPFILES,
                Some(WPARAM(hdrop(&[r"C:\AnyRemoteTest\fixture.txt"]).0 as usize)),
                None,
            );
        };
        drop_into(other);
        assert!(obs.observed.lock().unwrap().file_drop.pending.is_none());
        for revoke in [false, true] {
            drop_into(child);
            let pending = obs
                .observed
                .lock()
                .unwrap()
                .file_drop
                .pending
                .clone()
                .unwrap();
            let dlg = until(|| pending.hwnd());
            assert_ne!(GetWindowThreadProcessId(dlg, None), GetCurrentThreadId());
            assert_eq!(GetWindow(dlg, GW_OWNER).unwrap(), root);
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            until(|| {
                GetGUIThreadInfo(GetWindowThreadProcessId(dlg, None), &mut info).unwrap();
                (IsWindowVisible(dlg).as_bool()
                    && !info.hwndFocus.is_invalid()
                    && GetAncestor(info.hwndFocus, GA_ROOT) == dlg)
                    .then_some(())
            });
            let worker = OpenThread(
                THREAD_SYNCHRONIZE,
                false,
                GetWindowThreadProcessId(dlg, None),
            )
            .unwrap();
            assert!(obs.observed.lock().unwrap().transfer.is_none());
            if revoke {
                obs.observed.lock().unwrap().file_drop.update(None);
                refresh(None);
            } else {
                PostMessageW(Some(info.hwndFocus), WM_KEYDOWN, WPARAM(13), LPARAM(1)).unwrap();
                PostMessageW(
                    Some(info.hwndFocus),
                    WM_KEYUP,
                    WPARAM(13),
                    LPARAM(0xc01c0001),
                )
                .unwrap();
            }
            until(|| {
                (!IsWindow(Some(dlg)).as_bool()
                    && obs.observed.lock().unwrap().file_drop.pending.is_none())
                .then_some(())
            });
            assert!(obs.observed.lock().unwrap().transfer.is_none());
            until(|| {
                (WaitForSingleObject(worker, 0) == windows::Win32::Foundation::WAIT_OBJECT_0)
                    .then_some(())
            });
            windows::Win32::Foundation::CloseHandle(worker).unwrap();
        }
        assert_eq!(
            GetWindowLongW(child, GWL_EXSTYLE) as u32 & WS_EX_ACCEPTFILES.0,
            0
        );
        DestroyWindow(root).unwrap();
        DestroyWindow(other).unwrap();
        assert!(ROUTES.with_borrow(|r| r.is_empty()));
        SetThreadDesktop(original).unwrap();
        // The test child exits here, releasing this handle and TSF's desktop users.
    }
}
