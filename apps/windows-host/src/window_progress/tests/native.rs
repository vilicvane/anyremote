//! Every check uses only an owned hidden TOOLWINDOW. The real Shell publication
//! check is opt-in; it never shows/activates a window or sends native input.
use super::*;
use anyremote_windows_control::WindowTracker;
use std::{
    sync::{OnceLock, mpsc},
    thread,
};
use windows::Win32::{
    Foundation::{HWND, LRESULT},
    System::Com::*,
};

struct Data {
    publisher: Option<Publisher>,
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: WM_NCCREATE owns a valid CREATESTRUCT; the fixture Box outlives HWND.
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        // SAFETY: this own window stores only its source-side fixture pointer.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    // SAFETY: value is zero before WM_NCCREATE and our retained Box afterwards.
    let data = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Data).as_ref() };
    if let Some(publisher) = data.and_then(|data| data.publisher.as_ref())
        && let Some(reply) = publisher.message(message, wp, lp)
    {
        return reply;
    }
    // SAFETY: other native messages keep their ordinary window semantics.
    unsafe { DefWindowProcW(hwnd, message, wp, lp) }
}

struct Window {
    hwnd: HWND,
    _data: Box<Data>,
}

impl Window {
    fn new(cooperate: bool) -> Self {
        static CLASS: OnceLock<u16> = OnceLock::new();
        CLASS.get_or_init(|| {
            // SAFETY: process-lifetime class with the fixed source procedure.
            let atom = unsafe {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    lpszClassName: w!("AnyRemote.Progress.Readback.Test"),
                    ..Default::default()
                })
            };
            assert_ne!(atom, 0);
            atom
        });
        let mut data = Box::new(Data { publisher: None });
        // SAFETY: this own hidden TOOLWINDOW is never activated or added to the
        // visible taskbar. The Box pointer stays inside the source process.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("AnyRemote.Progress.Readback.Test"),
                w!("Progress readback fixture"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                100,
                None,
                None,
                None,
                Some((&mut *data as *mut Data).cast()),
            )
            .unwrap()
        };
        if cooperate {
            data.publisher = Some(Publisher::new(hwnd).unwrap());
        }
        Self { hwnd, _data: data }
    }

    fn publisher(&self) -> &Publisher {
        self._data.publisher.as_ref().unwrap()
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: destruction stays on the creating thread while Data is retained.
        unsafe { DestroyWindow(self.hwnd).unwrap() };
    }
}

fn reader(target: &TrackedWindow) -> mpsc::Receiver<Result<Option<Snapshot>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let target = target.clone();
    thread::spawn(move || {
        let _ = sender.send(read(&target));
    });
    receiver
}

fn receive(receiver: &mpsc::Receiver<Result<Option<Snapshot>>>) -> Result<Option<Snapshot>> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let mut message = MSG::default();
        // SAFETY: pump only this fixture thread, without dispatching input from
        // another thread, sending keys or activating an existing window.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if let Ok(result) = receiver.try_recv() {
            return result;
        }
        assert!(
            Instant::now() < until,
            "bounded progress worker did not finish"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn noncooperating_hidden_window_is_unavailable_and_same_thread_is_rejected() {
    let window = Window::new(false);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.hwnd).unwrap();
    assert!(read(&target).is_err());
    assert_eq!(receive(&reader(&target)).unwrap(), None);
}

#[test]
fn unresponsive_hidden_window_has_one_bounded_read_and_destroyed_identity_is_rejected() {
    let window = Window::new(false);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.hwnd).unwrap();
    let started = Instant::now();
    // Deliberately withhold this own thread's message pump. SendMessageTimeout
    // expires on the independent worker, and no pointer can outlive that call.
    assert_eq!(
        reader(&target)
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        None
    );
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "500 ms native budget plus scheduler margin"
    );
    drop(window);
    assert!(read(&target).is_err());
}

#[test]
#[ignore = "real ITaskbarList3 API; owned hidden TOOLWINDOW, no Shell pixel/visibility claim"]
fn cooperative_native_taskbar_publication_has_exact_states_values_and_lifecycle() {
    // SAFETY: COM is initialized and balanced on this dedicated fixture thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
    {
        let window = Window::new(true);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.hwnd).unwrap();
        let observed = || receive(&reader(&target)).unwrap();
        assert_eq!(observed(), None, "late history is unknown");
        window.publisher().set_value(37, 100).unwrap();
        assert_eq!(observed(), None, "value alone cannot invent Normal");
        for state in [State::Normal, State::Paused, State::Error] {
            window.publisher().set_state(state).unwrap();
            window
                .publisher()
                .set_value(u64::MAX - 1, u64::MAX)
                .unwrap();
            assert_eq!(
                observed(),
                Some(Snapshot {
                    state,
                    value: Some(Value {
                        completed: u64::MAX - 1,
                        total: u64::MAX
                    })
                })
            );
        }
        window.publisher().set_state(State::Indeterminate).unwrap();
        assert_eq!(
            observed(),
            Some(Snapshot {
                state: State::Indeterminate,
                value: None
            })
        );
        window.publisher().set_state(State::Error).unwrap();
        assert_eq!(
            observed(),
            Some(Snapshot {
                state: State::Error,
                value: None
            }),
            "generic Shell fill is not a real numerator"
        );
        window.publisher().set_state(State::NoProgress).unwrap();
        assert_eq!(
            observed(),
            Some(Snapshot {
                state: State::NoProgress,
                value: None
            })
        );
        // Invalidate only this fixture's cooperative history. No broadcast or
        // real Explorer restart is performed by the test.
        // SAFETY: registering a standard message name has no message dispatch.
        let restart = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        window.publisher().message(restart, WPARAM(0), LPARAM(0));
        assert_eq!(observed(), None);
    }
    // SAFETY: all source COM objects were dropped before balancing initialization.
    unsafe { CoUninitialize() };
}
