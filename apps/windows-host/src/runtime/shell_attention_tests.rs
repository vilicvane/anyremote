use super::*;
use anyremote_session::{Geometry, RequestId};

fn window(id: u64) -> WindowInfo {
    WindowInfo {
        window_id: id,
        app_id: 1,
        role: WindowRole::Independent,
        parent_window_id: None,
        title: "own fixture".into(),
        process_id: 1,
        dpi: 96,
        monitor_dpi: 96,
        geometry: Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, 1, 1],
            client: [0, 0, 1, 1],
            capture_origin: [0, 0],
        },
        visible: true,
        enabled: true,
        minimized: false,
        foreground: false,
    }
}
fn directory(model: &mut Model, connection: u64, ids: &[u64]) {
    model.delivered(
        connection,
        &ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: ids.iter().copied().map(window).collect(),
        },
    );
}
fn model() -> Model {
    let mut m = Model::default();
    m.replace(1, vec![(10, 1, 1)]).unwrap();
    directory(&mut m, 7, &[1]);
    m
}

#[test]
fn exact_flash_authorized_roots_only_and_bounded_coalescing() {
    let mut m = model();
    for event in [0, 1, 6, 13, 0x8004] {
        m.receive(event, 10);
    }
    m.receive(FLASH, 11);
    assert!(m.drain().is_empty());
    for _ in 0..100 {
        m.receive(FLASH, 10);
    }
    let hints = m.drain();
    assert_eq!(hints.len(), 1);
    assert_eq!((hints[0].connection, hints[0].window_id), (7, 1));
    assert!(m.drain().is_empty());
}
#[test]
fn new_connections_and_new_directory_entries_cannot_replay_an_earlier_hint() {
    let mut m = model();
    m.receive(FLASH, 10);
    directory(&mut m, 8, &[1]);
    directory(&mut m, 9, &[]);
    let hints = m.drain();
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].connection, 7);
    m.receive(FLASH, 10);
    assert_eq!(m.drain().len(), 2);
    m.known.remove(&7);
    m.receive(FLASH, 10);
    directory(&mut m, 7, &[1]);
    let hints = m.drain();
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].connection, 8);
}
#[test]
fn changed_identity_revision_desktop_or_retired_directory_discards_old_hint() {
    for (epoch, roots) in [
        (1, vec![(10, 2, 1)]),
        (1, vec![(10, 1, 2)]),
        (2, vec![(10, 1, 1)]),
        (1, vec![]),
    ] {
        let mut m = model();
        m.receive(FLASH, 10);
        m.replace(epoch, roots).unwrap();
        assert!(m.drain().is_empty());
    }
    let mut m = model();
    m.receive(FLASH, 10);
    m.delivered(7, &ServerEvent::WindowClosed { window_id: 1 });
    assert!(m.drain().is_empty());
    let mut m = model();
    m.receive(FLASH, 10);
    assert!(m.replace(1, vec![(10, 1, 1), (10, 2, 1)]).is_err());
    assert!(m.drain().is_empty());
}

#[test]
fn unchanged_root_reconciliation_keeps_hint_without_replaying_it_to_new_directory() {
    let mut m = model();
    m.receive(FLASH, 10);
    // A directory refresh caused by an unrelated window keeps the same strong
    // source identity/revision and desktop epoch. No global revision is a source.
    m.replace(1, vec![(10, 1, 1)]).unwrap();
    directory(&mut m, 7, &[1]);
    directory(&mut m, 8, &[1]);
    let hints = m.drain();
    assert_eq!(hints.len(), 1);
    assert_eq!((hints[0].connection, hints[0].window_id), (7, 1));
    assert!(m.drain().is_empty());
}
#[test]
fn hidden_observer_dispatch_filters_other_shell_messages_and_unregisters() {
    let mut observer = Observer::new().unwrap();
    observer.shared.borrow_mut().model = model();
    let message = observer.shared.borrow().message;
    // SAFETY: synchronous messages to this test's own hidden observer, not Shell
    // publication, real flashing, foreign APP dispatch or input. LPARAM is scalar.
    unsafe {
        let _ = SendMessageW(observer.hwnd, message, Some(WPARAM(6)), Some(LPARAM(10)));
        let _ = SendMessageW(
            observer.hwnd,
            message,
            Some(WPARAM(FLASH)),
            Some(LPARAM(11)),
        );
    }
    assert!(observer.shared.borrow_mut().model.drain().is_empty());
    // SAFETY: same owned hidden window, testing the registered WndProc only.
    unsafe {
        let _ = SendMessageW(
            observer.hwnd,
            message,
            Some(WPARAM(FLASH)),
            Some(LPARAM(10)),
        );
    }
    assert_eq!(observer.shared.borrow_mut().model.drain().len(), 1);
    observer.clear();
    drop(observer);
    assert!(Observer::new().is_ok());
}

#[test]
#[ignore = "real Shell FlashWindowEx: dedicated AnyRemote VM only; never run on user desktop"]
fn native_own_window_flash_reaches_registered_shell_observer() {
    use windows::{
        Win32::System::SystemInformation::{ComputerNamePhysicalNetBIOS, GetComputerNameExW},
        core::PWSTR,
    };
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: bounded native machine-name query; no environment-name spoofing.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalNetBIOS,
            Some(PWSTR(name.as_mut_ptr())),
            &mut len,
        )
        .unwrap();
    }
    let name = String::from_utf16(&name[..len as usize]).unwrap();
    assert!(
        [
            "ANYREMOTE-LAB",
            "ANYREMOTE-A9457",
            "ANYREMOTE-VIEW2",
            "ANYREMOTE-UI2"
        ]
        .iter()
        .any(|expected| name.eq_ignore_ascii_case(expected)),
        "native attention test requires the dedicated VM"
    );
    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: stop flashing and close only this test's own window, same UI thread.
            unsafe {
                let _ = FlashWindowEx(&FLASHWINFO {
                    cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                    hwnd: self.0,
                    dwFlags: FLASHW_STOP,
                    ..Default::default()
                });
                let _ = DestroyWindow(self.0);
            }
        }
    }
    // SAFETY: a fixture window in the already-gated dedicated VM, no activation.
    let source = Window(unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("AnyRemote own Shell attention fixture"),
            WS_OVERLAPPEDWINDOW,
            30,
            30,
            240,
            160,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    // SAFETY: only the explicit VM fixture is made visible without activation.
    unsafe {
        let _ = ShowWindow(source.0, SW_SHOWNOACTIVATE);
    }
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(source.0).unwrap();
    let observer = Observer::new().unwrap();
    {
        let mut shared = observer.shared.borrow_mut();
        shared
            .model
            .replace(1, vec![(source.0.0 as usize, target.id().value(), 1)])
            .unwrap();
        directory(&mut shared.model, 7, &[target.id().value()]);
    }
    // SAFETY: this single native Flash is limited to the explicit own VM HWND.
    // BOOL is the previous active state, not a success acknowledgement.
    unsafe {
        let _ = FlashWindowEx(&FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd: source.0,
            dwFlags: FLASHW_TRAY,
            uCount: 1,
            dwTimeout: 0,
        });
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        // SAFETY: dispatch only the fixture/observer thread's queue; no input generation.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        let hints = observer.shared.borrow_mut().model.drain();
        if !hints.is_empty() {
            assert_eq!(hints.len(), 1);
            assert_eq!(hints[0].window_id, target.id().value());
            target.validate().unwrap();
            break;
        }
        assert!(
            Instant::now() < deadline,
            "real Shell attention event not observed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
