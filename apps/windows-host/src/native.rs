use anyhow::{Context, Result, ensure};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::PCWSTR,
};

pub(crate) struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

pub(crate) struct Apartment;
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

pub(crate) fn activate(target: &TrackedWindow) -> Result<()> {
    target.validate()?;
    // SAFETY: the strong window lease is checked before operating on this explicit target.
    unsafe {
        if IsIconic(target.hwnd()).as_bool() {
            let _ = ShowWindowAsync(target.hwnd(), SW_RESTORE);
        }
        let _ = SetForegroundWindow(target.hwnd());
    }
    target.validate()?;
    ensure!(
        // SAFETY: read-only foreground query after the activation request.
        unsafe { GetForegroundWindow() } == target.hwnd(),
        "Windows denied foreground activation; no input was injected"
    );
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

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub(crate) fn set_title(hwnd: HWND, title: &str) {
    let text = wide(title);
    // SAFETY: title storage is terminated and lives through this synchronous call.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
    }
}
