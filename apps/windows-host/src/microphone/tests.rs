use super::*;
use anyremote_session::audio::PcmHeader;
use anyremote_windows_control::WindowTracker;
use std::{sync::mpsc, time::Duration};
use windows::{
    Win32::{
        Foundation::{HWND, WAIT_OBJECT_0},
        System::Threading::WaitForSingleObject,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

fn scope() -> Scope {
    Scope {
        connection: 2,
        attachment: 3,
        generation: 4,
    }
}
fn frame(sequence: u64) -> PcmFrame {
    PcmFrame {
        header: PcmHeader {
            attachment: 3,
            generation: 4,
            sequence,
            frames: 1,
            device_position: 0,
            qpc_100ns: 0,
            timestamp_valid: false,
            discontinuity: false,
            silent: true,
        },
        pcm: vec![0; 4],
    }
}
#[test]
fn ingress_preserves_exact_scope_and_discards_reorder_without_replay() {
    let mut ingress = Ingress::default();
    assert!(ingress.admit(scope(), &frame(2)).unwrap());
    assert!(!ingress.admit(scope(), &frame(1)).unwrap());
    assert!(!ingress.admit(scope(), &frame(2)).unwrap());
    assert!(
        ingress.admit(scope(), &frame(8)).unwrap(),
        "a bounded sequence gap is allowed"
    );
    let mut foreign = frame(9);
    foreign.header.generation = 5;
    assert!(ingress.admit(scope(), &foreign).is_err());
    foreign.header.generation = 4;
    foreign.header.attachment = 8;
    assert!(ingress.admit(scope(), &foreign).is_err());
    assert_eq!(ingress.sequence, 8);
    ingress.revoked = true;
    assert!(ingress.admit(scope(), &frame(9)).is_err());
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: own hidden fixture destroyed on its creating test thread.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn hidden() -> Window {
    // SAFETY: own hidden window; no ShowWindow, activation or synthetic input.
    Window(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Microphone route lifetime fixture"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            100,
            100,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    })
}

fn route(target: TrackedWindow) -> (Route, Arc<Shared>) {
    let shared = Arc::new(Shared {
        output: Playback::new().unwrap(),
        ingress: Mutex::new(Ingress::default()),
        family: RwLock::new(vec![target.clone()]),
        target,
        ready: AtomicBool::new(true),
    });
    let route = Route {
        scope: scope(),
        backend: RouteBackend::Legacy(Arc::clone(&shared)),
    };
    (route, shared)
}

#[test]
fn hidden_nonforeground_route_rejects_real_pcm_without_opening_a_device() {
    let window = hidden();
    let tracker = WindowTracker::new().unwrap();
    let (route, shared) = route(tracker.track(window.0).unwrap());
    assert!(route.push(frame(1)).is_err());
    assert!(!route.live());
    assert_eq!(shared.output.rendered_frames(), 0);
    assert!(shared.output.push(&[0; 4]).is_err());
}

#[test]
fn cloned_route_stops_immediately_but_terminal_reply_waits_for_original_worker_exit() {
    let window = hidden();
    let tracker = WindowTracker::new().unwrap();
    let (route, shared) = route(tracker.track(window.0).unwrap());
    let retained = route.clone();
    let mut microphone = Microphone::new().unwrap();
    let (release, waiting) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        retained.revoke();
        Ok(())
    });
    microphone.slot = Some(Slot {
        route: route.clone(),
        shared,
        request: None,
        stop_request: None,
        thread,
    });
    assert!(
        microphone
            .stop(7, RequestId::new(1).unwrap(), 3, 4)
            .is_err()
    );
    microphone
        .stop(2, RequestId::new(1).unwrap(), 3, 4)
        .unwrap();
    assert!(!route.live());
    assert!(route.push(frame(1)).is_err());
    assert!(microphone.drain().is_empty());
    assert!(!microphone.is_empty());
    let handle = HANDLE(microphone.slot.as_ref().unwrap().thread.as_raw_handle());
    release.send(()).unwrap();
    // SAFETY: manager retains this exact test worker handle; no device was opened.
    assert_eq!(unsafe { WaitForSingleObject(handle, 1000) }, WAIT_OBJECT_0);
    let notices = microphone.drain();
    assert!(
        matches!(&notices[..], [Notice::Stopped { result: Ok(()), stop_request: Some(request), .. }] if request.get() == 1)
    );
    assert!(microphone.is_empty());
}
