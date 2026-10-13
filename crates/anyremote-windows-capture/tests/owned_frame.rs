//! Opt-in compositor test on the dedicated lab VM, using only its own window.
#![cfg(windows)]

use anyremote_windows_capture::{Capture, ErrorKind, Options, Target};
use anyremote_windows_graphics::{Device, DevicePolicy};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::*,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

// The proc only paints this test's window; Windows owns its message parameters.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_PAINT {
        // SAFETY: hwnd belongs to this registered class; paint/brush ownership is paired.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let brush = CreateSolidBrush(COLORREF(0x003366cc));
            FillRect(dc, &paint.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &paint);
        }
        return LRESULT(0);
    }
    // SAFETY: unhandled messages are passed unchanged to the default window proc.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn wait_messages(deadline: Instant) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("capture notification deadline".into());
    }
    // SAFETY: no handles are borrowed; messages are dispatched only on their owner thread.
    unsafe {
        let wait = MsgWaitForMultipleObjectsEx(
            None,
            remaining.as_millis().max(1) as u32,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
        if wait == windows::Win32::Foundation::WAIT_TIMEOUT {
            return Err("capture notification timeout".into());
        }
        if wait == windows::Win32::Foundation::WAIT_FAILED {
            return Err(windows::core::Error::from_thread().into());
        }
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
fn assert_fixture_pixels(size: [u32; 2], bytes: &[u8]) {
    assert_eq!(bytes.len(), size[0] as usize * size[1] as usize * 4);
    // Check the newly exposed right/bottom region too, avoiding window chrome.
    for y in [80, size[1] / 2, size[1] - 32] {
        for x in [32, size[0] / 2, size[0] - 32] {
            let offset = (y as usize * size[0] as usize + x as usize) * 4;
            assert_eq!(&bytes[offset..offset + 3], &[0x33, 0x66, 0xcc]);
        }
    }
}

// Keep the target UI responsive on its own thread. A blocked target thread can
// prevent WGC's close notification, even with a free-threaded frame pool.
struct Fixture {
    hwnd: usize,
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<windows::core::Result<()>>>,
}
impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let (tx, rx) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || -> windows::core::Result<()> {
            let class = WNDCLASSW {
                lpfnWndProc: Some(proc),
                lpszClassName: w!("AnyRemoteCaptureCrateFixture"),
                ..Default::default()
            };
            // SAFETY: all window operations occur on this dedicated UI thread;
            // the static proc/class live until DestroyWindow and UnregisterClass.
            unsafe {
                assert_ne!(RegisterClassW(&class), 0);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class.lpszClassName,
                    w!("Owned frame test"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    420,
                    260,
                    None,
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )?;
                // Explicitly show this owned fixture even when a background task
                // launcher supplied STARTUPINFO with an initial hidden state.
                SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
                let _ = UpdateWindow(hwnd);
                tx.send((
                    hwnd.0 as usize,
                    windows::Win32::System::Threading::GetCurrentThreadId(),
                ))
                .unwrap();
                let result = (|| {
                    let mut msg = MSG::default();
                    loop {
                        let status = GetMessageW(&mut msg, None, 0, 0).0;
                        if status == -1 {
                            return Err(windows::core::Error::from_thread());
                        }
                        if status == 0 {
                            break;
                        }
                        match msg.message {
                            WM_APP => {
                                DestroyWindow(hwnd)?;
                            }
                            m if m == WM_APP + 1 => {
                                SetWindowPos(
                                    hwnd,
                                    None,
                                    0,
                                    0,
                                    620,
                                    380,
                                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                                )?;
                                let _ = InvalidateRect(Some(hwnd), None, true);
                                let _ = UpdateWindow(hwnd);
                            }
                            _ => {
                                DispatchMessageW(&msg);
                            }
                        }
                    }
                    Ok(())
                })();
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
                let _ = UnregisterClassW(class.lpszClassName, Some(HINSTANCE::default()));
                result
            }
        });
        let (hwnd, thread_id) = rx.recv_timeout(Duration::from_secs(8))?;
        Ok(Self {
            hwnd,
            thread_id,
            thread: Some(thread),
        })
    }
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }
    fn resize(&self) -> windows::core::Result<()> {
        // SAFETY: this is the live fixture's message thread; the message has no pointers.
        unsafe { PostThreadMessageW(self.thread_id, WM_APP + 1, WPARAM(0), LPARAM(0)) }
    }
    fn close(&self) -> windows::core::Result<()> {
        // SAFETY: only the fixture thread interprets this pointer-free command.
        unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: thread ownership is held until after the quit message and join.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
#[test]
#[ignore = "requires ANYREMOTE-LAB interactive desktop; creates a temporary test window"]
fn frame_outlives_capture_and_preserves_complete_pixels() {
    std::thread::spawn(|| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        assert_eq!(
            std::env::var("COMPUTERNAME").as_deref(),
            Ok("ANYREMOTE-LAB")
        );
        let window = Fixture::new()?;
        let hwnd = window.hwnd();
        // SAFETY: initialize this capture thread's queue before callbacks post wakeups.
        let capture_thread = unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            windows::Win32::System::Threading::GetCurrentThreadId()
        };
        let device = Device::new(DevicePolicy::HardwareOrWarp)?;
        let mut capture = Capture::start_with_device(
            device.clone(),
            Target::Window(hwnd),
            Options {
                allow_software: true,
                ..Default::default()
            },
            move || {
                // SAFETY: capture_thread owns the live queue; this message borrows no data.
                unsafe {
                    let _ = PostThreadMessageW(capture_thread, WM_APP + 2, WPARAM(0), LPARAM(0));
                }
            },
        )?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let frame = loop {
            if let Some(frame) = capture.try_frame()? {
                break frame;
            }
            wait_messages(deadline)?;
        };
        eprintln!("initial frame received");
        assert!(std::sync::Arc::ptr_eq(frame.image().device(), &device));
        let first_size = frame.size();
        window.resize()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let resized = loop {
            if let Some(next) = capture.try_frame()?
                && next.size()[0] > first_size[0]
                && next.size()[1] > first_size[1]
            {
                break next;
            }
            wait_messages(deadline)?;
        };
        eprintln!("resized frame received");
        window.close()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match capture.try_frame() {
                Err(e) if e.kind() == ErrorKind::SourceClosed => break,
                other => {
                    let _ = other?;
                }
            }
            wait_messages(deadline)?;
        }
        eprintln!("source closure received");
        assert!(capture.is_closed());
        drop(capture);
        assert_fixture_pixels(first_size, &frame.read_bgra()?);
        let resized = resized.into_image();
        assert_fixture_pixels(resized.size(), &resized.readback()?);
        drop(resized);
        drop(frame);
        drop(window);
        Ok(())
    })
    .join()
    .unwrap()
    .unwrap();
}
