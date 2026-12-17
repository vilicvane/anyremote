use super::*;
use std::os::windows::ffi::OsStrExt;

fn hwnd(value: usize) -> HWND {
    HWND(value as _)
}

#[test]
fn both_gui_queues_must_report_the_same_capture_and_source_active_root() {
    let root = hwnd(1);
    let receiver = hwnd(2);
    let source = GUITHREADINFO {
        hwndActive: root,
        hwndCapture: receiver,
        ..Default::default()
    };
    assert!(queue_matches(root, receiver, &source, &source));
    for (active, capture) in [
        (hwnd(3), receiver),
        (root, hwnd(3)),
        (root, HWND::default()),
    ] {
        let other = GUITHREADINFO {
            hwndActive: active,
            hwndCapture: capture,
            ..Default::default()
        };
        assert!(!queue_matches(root, receiver, &source, &other));
        assert!(!queue_matches(root, receiver, &other, &source));
    }
    assert!(!queue_matches(root, HWND::default(), &source, &source));
    assert!(!queue_matches(root, root, &source, &source));
    assert!(!queue_matches(HWND::default(), receiver, &source, &source));
}

#[test]
fn detached_broker_queue_requires_active_root_empty_win32_queues_and_live_broker_capture() {
    let root = hwnd(1);
    let receiver = hwnd(2);
    let detached = GUITHREADINFO {
        hwndActive: root,
        hwndCapture: HWND::default(),
        ..Default::default()
    };
    let broker = GUITHREADINFO {
        hwndCapture: receiver,
        ..Default::default()
    };

    assert!(detached_broker_queue_matches(
        root, receiver, &detached, &detached, &broker
    ));
    assert!(!detached_broker_queue_matches(
        root,
        receiver,
        &detached,
        &detached,
        &GUITHREADINFO::default()
    ));
    assert!(!detached_broker_queue_matches(
        root,
        receiver,
        &GUITHREADINFO {
            hwndCapture: hwnd(3),
            ..detached
        },
        &detached,
        &broker
    ));
    assert!(!detached_broker_queue_matches(
        root,
        receiver,
        &GUITHREADINFO {
            hwndActive: hwnd(3),
            ..detached
        },
        &detached,
        &broker
    ));
}

#[test]
fn matching_image_names_never_substitute_for_the_original_file_identity() {
    let identity = |name: &str, volume, id| ImageIdentity {
        name: name.into(),
        volume,
        id: [id; 16],
    };
    let expected = identity(
        r"\Device\Volume\Windows\System32\DataExchangeHost.exe",
        1,
        4,
    );
    assert!(expected.matches(&identity(
        r"\device\volume\windows\system32\dataexchangehost.exe",
        1,
        4
    )));
    assert!(!expected.matches(&identity(&expected.name, 1, 5)));
    assert!(!expected.matches(&identity(&expected.name, 2, 4)));
    assert!(!expected.matches(&identity(r"\Device\Volume\User\DataExchangeHost.exe", 1, 4)));
}

#[test]
fn native_retained_thread_cannot_validate_after_its_original_lifetime_ends() {
    use std::sync::mpsc;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    let (ids, id) = mpsc::sync_channel(1);
    let (stop, stopping) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        // SAFETY: Queries only this test's new non-UI thread.
        ids.send(unsafe { GetCurrentThreadId() }).unwrap();
        stopping.recv().unwrap();
    });
    let tid = id.recv().unwrap();
    // SAFETY: This owned thread remains alive until the explicit stop below.
    let retained = OwnedHandle(
        unsafe {
            OpenThread(
                THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE,
                false,
                tid,
            )
        }
        .unwrap(),
    );
    assert!(alive(retained.0).is_ok());
    stop.send(()).unwrap();
    worker.join().unwrap();
    assert!(matches!(alive(retained.0), Err(Error::StaleTarget)));
    assert!(matches!(alive(retained.0), Err(Error::StaleTarget)));
}

#[test]
fn native_self_image_matches_retained_file_but_is_not_a_system_drag_receiver() {
    let process = open_process(std::process::id()).unwrap();
    let path: Vec<u16> = std::env::current_exe()
        .unwrap()
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let own = image_file(&path).unwrap();
    assert!(matches_image(process.0, own.0).unwrap());
    // Only read the installed OS file. Never start DataExchangeHost or inspect
    // any real desktop window/capture, and never call this a receiver positive.
    let system = system_image().unwrap();
    assert!(!matches_image(process.0, system.0).unwrap());
    assert_eq!(
        process_scope(process.0).unwrap(),
        process_scope(process.0).unwrap()
    );
}
