use anyhow::{Context, Result, ensure};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::{
    Foundation::{LPARAM, RECT, WPARAM},
    Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
    System::{
        Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        Threading::GetCurrentThreadId,
    },
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

pub(crate) struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

pub(crate) struct Apartment;

/// Retains the selected process lifetime so a reused PID cannot inherit a grant.
pub(crate) struct ProcessLease {
    handle: windows::Win32::Foundation::HANDLE,
    pid: u32,
}
impl ProcessLease {
    pub fn open(pid: u32) -> Result<Self> {
        use windows::Win32::System::Threading::*;
        // SAFETY: read/wait only; the handle is owned and closed exactly once.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }?;
        Ok(Self { handle, pid })
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn handle(&self) -> windows::Win32::Foundation::HANDLE {
        self.handle
    }
    pub fn duplicate(&self) -> Result<Self> {
        use windows::Win32::{
            Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE},
            System::Threading::GetCurrentProcess,
        };
        let mut handle = HANDLE::default();
        // SAFETY: duplicate a retained process object, never reopen a numeric PID.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.handle,
                GetCurrentProcess(),
                &mut handle,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )?;
        }
        Ok(Self {
            handle,
            pid: self.pid,
        })
    }
    pub fn alive(&self) -> bool {
        // SAFETY: querying the retained process lifetime never blocks.
        unsafe {
            windows::Win32::System::Threading::WaitForSingleObject(self.handle, 0)
                == windows::Win32::Foundation::WAIT_TIMEOUT
        }
    }
}
impl Drop for ProcessLease {
    fn drop(&mut self) {
        // SAFETY: this owns the process handle.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}
pub(crate) fn trace(stage: &str, attachment: Option<u64>) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_micros())
        .unwrap_or(0);
    // SAFETY: queries the calling thread without changing its state.
    let thread = unsafe { GetCurrentThreadId() };
    eprintln!(
        "{}",
        serde_json::json!({"event":"lifecycle","stage":stage,"attachment":attachment,"at_unix_us":at,"pid":std::process::id(),"tid":thread})
    );
}
impl Apartment {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: one explicit MTA reference is owned by this runtime thread until all native resources drop.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful initialization on this same runtime thread.
        unsafe { CoUninitialize() };
    }
}

impl PhysicalPixels {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: this changes only the host's runtime thread before native resources are created.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(!previous.0.is_null(), "enable physical-pixel host geometry");
        Ok(Self(previous))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: restores this thread's saved context after its owned resources are dropped.
        let _ = unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

pub(crate) fn title(target: &TrackedWindow) -> Result<String> {
    target.validate()?;
    let mut text = [0_u16; 512];
    // SAFETY: bounded writable UTF-16 storage; GetWindowText does not send to another process's proc.
    let count = unsafe { GetWindowTextW(target.hwnd(), &mut text) };
    target.validate()?;
    Ok(String::from_utf16_lossy(&text[..count.max(0) as usize]))
}

pub(crate) fn activate(target: &TrackedWindow, connection: u64, request_id: u64) -> Result<()> {
    target.validate()?;
    let started = Instant::now();
    let requested_at_unix_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|time| time.as_micros());
    // SAFETY: the strong window lease is checked before operating on this explicit target.
    let (calling_tid, target_tid, target_pid, before, after, minimized, returned) = unsafe {
        let calling_tid = GetCurrentThreadId();
        let mut target_pid = 0;
        let target_tid = GetWindowThreadProcessId(target.hwnd(), Some(&mut target_pid));
        let before = GetForegroundWindow();
        let minimized = IsIconic(target.hwnd()).as_bool();
        if minimized {
            let _ = ShowWindowAsync(target.hwnd(), SW_RESTORE);
        }
        let returned = SetForegroundWindow(target.hwnd()).as_bool();
        let after = GetForegroundWindow();
        (
            calling_tid,
            target_tid,
            target_pid,
            before,
            after,
            minimized,
            returned,
        )
    };
    let validation = target.validate();
    // Preserve the native return and both observations: a delayed transition must
    // not be diagnosed as a policy denial solely from the immediate HWND sample.
    eprintln!(
        "{}",
        serde_json::json!({
            "event":"activation_attempt",
            "connection_id":connection,
            "request_id":request_id,
            "requested_at_unix_us":requested_at_unix_us,
            "elapsed_us":started.elapsed().as_micros(),
            "calling_pid":std::process::id(),
            "calling_tid":calling_tid,
            "target_pid":target_pid,
            "target_tid":target_tid,
            "target_hwnd":target.hwnd().0 as usize,
            "window_id":target.id().value(),
            "foreground_before":before.0 as usize,
            "foreground_after":after.0 as usize,
            "minimized_before":minimized,
            "set_foreground_returned":returned,
            "identity_valid_after":validation.is_ok(),
        })
    );
    validation?;
    if after != target.hwnd() {
        return Err(anyremote_windows_control::Error::NotForeground.into());
    }
    Ok(())
}

pub(crate) fn resize(target: &TrackedWindow, size: [u32; 2]) -> Result<()> {
    ensure!(
        size.iter().all(|n| (64..=8192).contains(n)),
        "client size must be 64..=8192 physical pixels"
    );
    let snapshot = target.snapshot()?;
    let hwnd = target.hwnd();
    // SAFETY: read only the current validated window's style and menu.
    let (style, ex_style, menu) = unsafe {
        (
            WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32),
            WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32),
            !GetMenu(hwnd).is_invalid(),
        )
    };
    let mut rect = RECT {
        right: size[0] as i32,
        bottom: size[1] as i32,
        ..Default::default()
    };
    // SAFETY: initialized rectangle and styles; this computes an outer extent without changing a window.
    unsafe { AdjustWindowRectExForDpi(&mut rect, style, menu, ex_style, snapshot.dpi) }
        .context("compute outer size for physical client extent")?;
    target.validate()?;
    // SAFETY: only the explicitly attached target is resized; source position and z-order are preserved.
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
    .context("resize attached window")
}

pub(crate) fn capture_origin(snapshot: &WindowSnapshot, frame_size: [u32; 2]) -> Result<[i32; 2]> {
    let mut bounds = RECT::default();
    // SAFETY: bounds is correctly sized output for the DWM extended-frame attribute.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            snapshot.hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm.is_ok()
        && [bounds.right - bounds.left, bounds.bottom - bounds.top] == frame_size.map(|n| n as i32)
    {
        return Ok([bounds.left, bounds.top]);
    }
    if [snapshot.window.width(), snapshot.window.height()] == frame_size {
        return Ok([snapshot.window.left, snapshot.window.top]);
    }
    anyhow::bail!("captured extent does not match current DWM/window geometry")
}

pub(crate) fn wake_thread(thread_id: u32, message: u32) {
    // SAFETY: a pointer-free wake message is posted only after the runtime creates its queue.
    unsafe {
        let _ = PostThreadMessageW(thread_id, message, WPARAM(0), LPARAM(0));
    }
}
