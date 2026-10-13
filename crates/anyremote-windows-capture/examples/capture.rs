//! Capture one explicitly chosen HWND/HMONITOR; no desktop discovery or input.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_capture::{Capture, Options, Target};
    use std::time::{Duration, Instant};
    use windows::Win32::{
        Foundation::{HWND, LPARAM, WAIT_FAILED, WAIT_TIMEOUT, WPARAM},
        Graphics::Gdi::HMONITOR,
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::*,
    };
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 2 {
        return Err("usage: capture window|monitor DECIMAL_HANDLE".into());
    }
    let handle = args[1].parse::<usize>()?;
    let target = match args[0].as_str() {
        "window" => Target::Window(HWND(handle as *mut _)),
        "monitor" => Target::Monitor(HMONITOR(handle as *mut _)),
        _ => return Err("expected window or monitor".into()),
    };
    // SAFETY: create this worker's queue before a callback can post its wakeup.
    let thread_id = unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    let mut capture = Capture::start(target, Options::default(), move || {
        // SAFETY: the owner thread is alive during capture; the message borrows no data.
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_APP, WPARAM(0), LPARAM(0));
        }
    })?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(frame) = capture.try_frame()? {
            println!(
                "size={:?} qpc_100ns={} software={}",
                frame.size(),
                frame.timestamp_100ns(),
                capture.uses_software_device()
            );
            // GPU encoders can use frame.texture() directly. No pixels are saved here.
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("capture deadline expired".into());
        }
        // SAFETY: no handles are borrowed; dispatch runs on the message-owning
        // thread so native item closure notifications can complete too.
        unsafe {
            let result = MsgWaitForMultipleObjectsEx(
                None,
                remaining.as_millis().max(1) as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            if result == WAIT_TIMEOUT {
                return Err("capture deadline expired".into());
            }
            if result == WAIT_FAILED {
                return Err(windows::core::Error::from_thread().into());
            }
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    return Err("capture worker was asked to quit".into());
                }
                DispatchMessageW(&message);
            }
        }
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows 11.");
}
