//! Temporary client window for viewing and interacting with a remote Windows
//! UAC secure desktop (`WinSta0\Winlogon`) over an `ARUC` QUIC stream.

use anyhow::{Context, Result, ensure};
use anyremote_session::{
    Button,
    uac::{ClientEvent, ServerFrame, Stream},
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    mem::size_of,
    sync::{Arc, Mutex, Once},
};
use tokio::sync::mpsc;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateSolidBrush, DIB_RGB_COLORS,
            DeleteObject, EndPaint, FillRect, GetMonitorInfoW, HALFTONE, HBRUSH, HGDIOBJ,
            InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, PAINTSTRUCT,
            SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentProcessId},
        UI::{
            HiDpi::{
                AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                GetDpiForWindow, SetThreadDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_F4, VK_MENU},
            WindowsAndMessaging::{
                CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
                DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClassNameW, GetClientRect,
                GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
                GetWindowThreadProcessId, IDC_ARROW, IsWindow, IsWindowVisible, LoadCursorW, MSG,
                PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNORMAL, SWP_NOZORDER,
                SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
                WM_APP, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN,
                WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
                WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN,
                WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
                WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
            },
        },
    },
    core::w,
};

const WM_UAC_FRAME: u32 = WM_APP + 76;
const WM_UAC_CLOSE: u32 = WM_APP + 77;
const WINDOW_TITLE_ZH: windows::core::PCWSTR = w!("AnyRemote · 远端安全桌面 (UAC)");
const WINDOW_TITLE_EN: windows::core::PCWSTR = w!("AnyRemote · Remote Secure Desktop (UAC)");
const WINDOW_CLASS: windows::core::PCWSTR = w!("AnyRemoteUacSecureDesktopView");

fn uac_window_title() -> windows::core::PCWSTR {
    if crate::ui_locale().is_zh() {
        WINDOW_TITLE_ZH
    } else {
        WINDOW_TITLE_EN
    }
}
const WINDOW_CLASS_NAME: &str = "AnyRemoteUacSecureDesktopView";

/// Returns `true` when `hwnd` is a live remote UAC viewer window owned by this process.
pub fn is_uac_viewer_window(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let h = HWND(hwnd as *mut _);
    // SAFETY: read-only window validity, PID, and class query on arbitrary HWND value.
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid != GetCurrentProcessId() {
            return false;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(h, &mut buf);
        len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == WINDOW_CLASS_NAME
    }
}

static REGISTER_CLASS: Once = Once::new();
static LIVE_UAC_VIEWER_HWND: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);
static LAST_FOREGROUND_UAC_CLOSE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Brings any live, visible remote UAC viewer window in this process to the foreground.
pub fn focus_live_uac_viewer_window() -> bool {
    let raw = LIVE_UAC_VIEWER_HWND.load(std::sync::atomic::Ordering::Acquire);
    if !is_uac_viewer_window(raw) {
        return false;
    }
    let h = HWND(raw as *mut _);
    // SAFETY: live in-process UAC viewer HWND verified above.
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            return false;
        }
        let _ = ShowWindow(h, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(h);
    }
    true
}

pub(crate) fn take_recent_uac_foreground_handoff() -> bool {
    let mut guard = LAST_FOREGROUND_UAC_CLOSE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .take()
        .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(5))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ViewportFit {
    pub dest_x: i32,
    pub dest_y: i32,
    pub dest_w: i32,
    pub dest_h: i32,
}

pub(crate) fn compute_viewport(
    client_w: i32,
    client_h: i32,
    src_w: i32,
    src_h: i32,
) -> ViewportFit {
    if client_w <= 0 || client_h <= 0 || src_w <= 0 || src_h <= 0 {
        return ViewportFit {
            dest_x: 0,
            dest_y: 0,
            dest_w: 0,
            dest_h: 0,
        };
    }
    let scale_w = i64::from(client_w) * i64::from(src_h);
    let scale_h = i64::from(client_h) * i64::from(src_w);
    let (dest_w, dest_h) = if scale_w <= scale_h {
        let dw = client_w.max(1);
        let dh = ((i64::from(dw) * i64::from(src_h) + i64::from(src_w) / 2) / i64::from(src_w))
            .max(1) as i32;
        (dw, dh.min(client_h))
    } else {
        let dh = client_h.max(1);
        let dw = ((i64::from(dh) * i64::from(src_w) + i64::from(src_h) / 2) / i64::from(src_h))
            .max(1) as i32;
        (dw.min(client_w), dh)
    };
    ViewportFit {
        dest_x: (client_w - dest_w) / 2,
        dest_y: (client_h - dest_h) / 2,
        dest_w,
        dest_h,
    }
}

pub(crate) fn map_client_to_remote(
    cx: i32,
    cy: i32,
    fit: ViewportFit,
    [ml, mt, mw, mh]: [i32; 4],
) -> Option<(i32, i32)> {
    if fit.dest_w <= 0 || fit.dest_h <= 0 || mw <= 0 || mh <= 0 {
        return None;
    }
    let rel_x = (cx - fit.dest_x).clamp(0, fit.dest_w - 1);
    let rel_y = (cy - fit.dest_y).clamp(0, fit.dest_h - 1);
    let rx = ml
        + ((i64::from(rel_x) * i64::from(mw)) / i64::from(fit.dest_w)).clamp(0, i64::from(mw - 1))
            as i32;
    let ry = mt
        + ((i64::from(rel_y) * i64::from(mh)) / i64::from(fit.dest_h)).clamp(0, i64::from(mh - 1))
            as i32;
    Some((rx, ry))
}

pub(crate) async fn handle_uac_stream(
    mut stream: Stream,
    authorized: Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    if !authorized.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    let Some(first_frame) = stream.read_frame().await? else {
        return Ok(());
    };
    if !authorized.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }

    let inbox: Arc<Mutex<VecDeque<ServerFrame>>> = Arc::new(Mutex::new(VecDeque::new()));
    inbox
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(first_frame);

    let (ev_tx, mut ev_rx) = mpsc::channel::<ClientEvent>(256);
    let (hwnd_tx, hwnd_rx) = tokio::sync::oneshot::channel::<isize>();
    let gui_inbox = Arc::clone(&inbox);

    let gui_thread = std::thread::Builder::new()
        .name("anyremote-uac-viewer".into())
        .spawn(move || {
            let _ = run_uac_window(gui_inbox, ev_tx, hwnd_tx);
        })
        .context("spawn UAC viewer thread")?;

    let Ok(hwnd_raw) = hwnd_rx.await else {
        let _ = gui_thread.join();
        return Ok(());
    };

    loop {
        if !authorized.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        tokio::select! {
            frame_res = stream.read_frame() => {
                match frame_res {
                    Ok(Some(frame)) => {
                        {
                            let mut q = inbox.lock().unwrap_or_else(|e| e.into_inner());
                            if q.len() >= 16 && frame.keyframe {
                                q.clear();
                            }
                            if q.len() < 32 {
                                q.push_back(frame);
                            }
                        }
                        // SAFETY: post wakeup message to live UAC viewer window.
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(hwnd_raw as *mut _)),
                                WM_UAC_FRAME,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            maybe_ev = ev_rx.recv() => {
                match maybe_ev {
                    Some(ev) => {
                        if stream.write_event(&ev).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    // SAFETY: ask UAC viewer window to close now that the remote UAC session ended.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            WM_UAC_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
    }
    let _ = stream.finish();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = gui_thread.join();
    })
    .await;
    Ok(())
}

struct WindowState {
    inbox: Arc<Mutex<VecDeque<ServerFrame>>>,
    events: mpsc::Sender<ClientEvent>,
    monitor_bounds: [i32; 4],
    pixels: Vec<u8>,
    buttons_down: u8,
    shown: bool,
    was_foreground_on_close: bool,
    prev_foreground: HWND,
    bg_brush: HBRUSH,
}

impl WindowState {
    fn client_fit(&self, hwnd: HWND) -> (RECT, ViewportFit) {
        let mut rc = RECT::default();
        // SAFETY: read client rectangle into stack storage.
        let _ = unsafe { GetClientRect(hwnd, &mut rc) };
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        let fit = compute_viewport(cw, ch, self.monitor_bounds[2], self.monitor_bounds[3]);
        (rc, fit)
    }

    fn map_lparam(&self, hwnd: HWND, lparam: LPARAM) -> Option<(i32, i32)> {
        let cx = (lparam.0 & 0xFFFF) as i16 as i32;
        let cy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let (_, fit) = self.client_fit(hwnd);
        map_client_to_remote(cx, cy, fit, self.monitor_bounds)
    }
}

fn drain_frames(state_cell: &RefCell<WindowState>, hwnd: HWND) {
    let (bounds, should_position, first_show) = {
        let mut st = state_cell.borrow_mut();
        let frames: Vec<ServerFrame> = {
            let mut q = st.inbox.lock().unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        if frames.is_empty() {
            return;
        }

        let mut resized = false;
        for frame in frames {
            let Ok(bgra) = frame.decompress_bgra() else {
                continue;
            };
            let [_, _, mw, mh] = frame.monitor_bounds;
            let total = (mw as usize) * (mh as usize) * 4;
            if frame.keyframe
                || st.monitor_bounds != frame.monitor_bounds
                || st.pixels.len() != total
            {
                if st.monitor_bounds[2] != mw || st.monitor_bounds[3] != mh {
                    resized = true;
                }
                st.monitor_bounds = frame.monitor_bounds;
                st.pixels.resize(total, 0);
            }
            let [dx, dy, dw, dh] = frame.dirty_rect;
            if dx == 0 && dy == 0 && dw == mw as u32 && dh == mh as u32 && bgra.len() == total {
                st.pixels.copy_from_slice(&bgra);
            } else {
                let dst_stride = (mw as usize) * 4;
                let src_stride = (dw as usize) * 4;
                for row in 0..(dh as usize) {
                    let src_off = row * src_stride;
                    let dst_off = ((dy as usize) + row) * dst_stride + (dx as usize) * 4;
                    if src_off + src_stride <= bgra.len() && dst_off + src_stride <= st.pixels.len()
                    {
                        st.pixels[dst_off..dst_off + src_stride]
                            .copy_from_slice(&bgra[src_off..src_off + src_stride]);
                    }
                }
            }
        }

        let valid_size = st.monitor_bounds[2] > 0 && st.monitor_bounds[3] > 0;
        let should_position = (!st.shown || resized) && valid_size;
        let first_show = !st.shown && valid_size;
        if first_show {
            st.shown = true;
        }
        (st.monitor_bounds, should_position, first_show)
    };

    if should_position {
        position_uac_window(hwnd, bounds[2], bounds[3]);
        if first_show {
            // SAFETY: remember any in-process foreground window (e.g. Launcher)
            // before showing and foregrounding UAC without holding a RefCell borrow.
            unsafe {
                let prev = GetForegroundWindow();
                let mut pid = 0u32;
                if !prev.0.is_null() {
                    GetWindowThreadProcessId(prev, Some(&mut pid));
                }
                if pid == GetCurrentProcessId() {
                    state_cell.borrow_mut().prev_foreground = prev;
                }
                LIVE_UAC_VIEWER_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Release);
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    // SAFETY: request immediate repaint of updated UAC surface.
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

impl Drop for WindowState {
    fn drop(&mut self) {
        if !self.bg_brush.0.is_null() {
            // SAFETY: delete owned solid brush on teardown.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
            }
        }
    }
}

fn position_uac_window(hwnd: HWND, src_w: i32, src_h: i32) {
    let mut pt = POINT::default();
    // SAFETY: query current cursor position to choose the user's active local monitor.
    let _ = unsafe { GetCursorPos(&mut pt) };
    // SAFETY: obtain monitor containing cursor (or primary fallback).
    let mon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read work area of active local monitor.
    if !unsafe { GetMonitorInfoW(mon, &mut info) }.as_bool() {
        return;
    }
    let work = info.rcWork;
    let max_cw = (((work.right - work.left) * 84) / 100).max(480);
    let max_ch = (((work.bottom - work.top) * 84) / 100).max(360);
    let fit = compute_viewport(max_cw.min(src_w), max_ch.min(src_h), src_w, src_h);
    let target_cw = fit.dest_w.max(480);
    let target_ch = fit.dest_h.max(360);

    // SAFETY: query window DPI for exact outer frame calculation.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let mut outer = RECT {
        left: 0,
        top: 0,
        right: target_cw,
        bottom: target_ch,
    };
    // SAFETY: compute outer window rect matching WS_OVERLAPPEDWINDOW at target DPI.
    let _ = unsafe {
        AdjustWindowRectExForDpi(&mut outer, WS_OVERLAPPEDWINDOW, false, WS_EX_TOPMOST, dpi)
    };
    let win_w = (outer.right - outer.left).min(work.right - work.left);
    let win_h = (outer.bottom - outer.top).min(work.bottom - work.top);
    let win_x = work.left + ((work.right - work.left) - win_w) / 2;
    let win_y = work.top + ((work.bottom - work.top) - win_h) / 2;
    // SAFETY: place UAC window centered on the user's active monitor work area.
    let _ = unsafe { SetWindowPos(hwnd, None, win_x, win_y, win_w, win_h, SWP_NOZORDER) };
}

fn run_uac_window(
    inbox: Arc<Mutex<VecDeque<ServerFrame>>>,
    events: mpsc::Sender<ClientEvent>,
    hwnd_tx: tokio::sync::oneshot::Sender<isize>,
) -> Result<()> {
    // SAFETY: render remote UAC pixels in native physical monitor pixels.
    let prev_dpi =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    struct DpiGuard(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
    impl Drop for DpiGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: restore prior thread DPI context on exit.
                unsafe {
                    let _ = SetThreadDpiAwarenessContext(self.0);
                }
            }
        }
    }
    let _dpi_guard = DpiGuard(prev_dpi);

    // SAFETY: obtain current executable module handle.
    let hinstance = unsafe { GetModuleHandleW(None)? };
    REGISTER_CLASS.call_once(|| {
        // SAFETY: load standard system arrow cursor.
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(uac_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: cursor,
            lpszClassName: WINDOW_CLASS,
            ..Default::default()
        };
        // SAFETY: register process-lived UAC window class once.
        let _ = unsafe { RegisterClassW(&wc) };
    });

    // SAFETY: allocate solid Carbon #161616 letterbox brush.
    let bg_brush = unsafe { CreateSolidBrush(COLORREF(0x00161616)) };
    let state = Box::new(RefCell::new(WindowState {
        inbox,
        events,
        monitor_bounds: [0; 4],
        pixels: Vec::new(),
        buttons_down: 0,
        shown: false,
        was_foreground_on_close: false,
        prev_foreground: HWND::default(),
        bg_brush,
    }));
    let state_ptr = Box::into_raw(state);

    // SAFETY: create topmost UAC viewer window so it sits above the topmost Launcher popup.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            WINDOW_CLASS,
            uac_window_title(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            960,
            640,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    };
    let hwnd = match hwnd {
        Ok(h) if !h.0.is_null() => h,
        res => {
            // SAFETY: reclaim state_ptr if CreateWindowExW failed.
            unsafe {
                drop(Box::from_raw(state_ptr));
            }
            return Err(match res {
                Err(error) => {
                    anyhow::Error::from(error).context("CreateWindowExW for UAC viewer failed")
                }
                Ok(_) => anyhow::anyhow!("null UAC HWND"),
            });
        }
    };
    ensure!(!hwnd.0.is_null(), "UAC viewer HWND is null");

    // SAFETY: attach WindowState pointer to GWLP_USERDATA before pumping messages.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    // Drain the initial keyframe and show the window immediately.
    // SAFETY: state_ptr is valid until WM_DESTROY reclaims it.
    unsafe {
        drain_frames(&*state_ptr, hwnd);
    }

    let _ = hwnd_tx.send(hwnd.0 as isize);

    let mut msg = MSG::default();
    // SAFETY: standard STA message pump for this thread's UAC window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn uac_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: read WindowState pointer installed on GWLP_USERDATA for this thread's HWND.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut RefCell<WindowState>;
    if ptr.is_null() {
        // SAFETY: default Win32 procedure before GWLP_USERDATA is set.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    if msg == WM_DESTROY {
        let _ = LIVE_UAC_VIEWER_HWND.compare_exchange(
            hwnd.0 as isize,
            0,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
        // SAFETY: detach and reclaim WindowState once during window destruction,
        // restoring focus to our still-visible in-process Launcher if it was foreground.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let boxed = Box::from_raw(ptr);
            let (prev, was_fg) = {
                let st = boxed.borrow();
                (
                    st.prev_foreground,
                    st.was_foreground_on_close || GetForegroundWindow() == hwnd,
                )
            };
            drop(boxed);
            if !prev.0.is_null()
                && IsWindow(Some(prev)).as_bool()
                && IsWindowVisible(prev).as_bool()
            {
                let _ = SetForegroundWindow(prev);
            } else if was_fg {
                *LAST_FOREGROUND_UAC_CLOSE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
            }
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }

    // SAFETY: ptr is valid and exclusively accessed on this single GUI thread.
    let state_cell = unsafe { &*ptr };

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_UAC_FRAME => {
            drain_frames(state_cell, hwnd);
            LRESULT(0)
        }
        WM_UAC_CLOSE => {
            // SAFETY: record foreground ownership before DestroyWindow clears it.
            let is_fg = unsafe { GetForegroundWindow() == hwnd };
            state_cell.borrow_mut().was_foreground_on_close |= is_fg;
            // SAFETY: destroy our UAC window when remote UAC stream closes.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: record foreground ownership before DestroyWindow clears it.
            let is_fg = unsafe { GetForegroundWindow() == hwnd };
            let events = {
                let mut st = state_cell.borrow_mut();
                st.was_foreground_on_close |= is_fg;
                st.events.clone()
            };
            let _ = events.try_send(ClientEvent::ReleaseAll);
            let _ = events.try_send(ClientEvent::Key {
                virtual_key: 0x1B,
                scan_code: 0x01,
                extended: false,
                down: true,
            });
            let _ = events.try_send(ClientEvent::Key {
                virtual_key: 0x1B,
                scan_code: 0x01,
                extended: false,
                down: false,
            });
            // SAFETY: destroy window after sending Escape cancellation to remote UAC.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: begin paint cycle on this HWND.
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            {
                let st = state_cell.borrow();
                let (rc, fit) = st.client_fit(hwnd);
                let [_, _, mw, mh] = st.monitor_bounds;
                if mw > 0 && mh > 0 && fit.dest_w > 0 && fit.dest_h > 0 && !st.pixels.is_empty() {
                    // Paint letterbox margins around the aspect-fitted UAC surface.
                    if fit.dest_y > rc.top {
                        let top_bar = RECT {
                            left: rc.left,
                            top: rc.top,
                            right: rc.right,
                            bottom: fit.dest_y,
                        };
                        // SAFETY: fill top letterbox rect.
                        unsafe {
                            let _ = FillRect(hdc, &top_bar, st.bg_brush);
                        }
                    }
                    if fit.dest_y + fit.dest_h < rc.bottom {
                        let bot_bar = RECT {
                            left: rc.left,
                            top: fit.dest_y + fit.dest_h,
                            right: rc.right,
                            bottom: rc.bottom,
                        };
                        // SAFETY: fill bottom letterbox rect.
                        unsafe {
                            let _ = FillRect(hdc, &bot_bar, st.bg_brush);
                        }
                    }
                    if fit.dest_x > rc.left {
                        let left_bar = RECT {
                            left: rc.left,
                            top: fit.dest_y,
                            right: fit.dest_x,
                            bottom: fit.dest_y + fit.dest_h,
                        };
                        // SAFETY: fill left letterbox rect.
                        unsafe {
                            let _ = FillRect(hdc, &left_bar, st.bg_brush);
                        }
                    }
                    if fit.dest_x + fit.dest_w < rc.right {
                        let right_bar = RECT {
                            left: fit.dest_x + fit.dest_w,
                            top: fit.dest_y,
                            right: rc.right,
                            bottom: fit.dest_y + fit.dest_h,
                        };
                        // SAFETY: fill right letterbox rect.
                        unsafe {
                            let _ = FillRect(hdc, &right_bar, st.bg_brush);
                        }
                    }

                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: mw,
                            biHeight: -mh,
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    // SAFETY: HALFTONE StretchDIBits renders crisp text from st.pixels.
                    unsafe {
                        let _ = SetStretchBltMode(hdc, HALFTONE);
                        let _ = SetBrushOrgEx(hdc, 0, 0, None);
                        let _ = StretchDIBits(
                            hdc,
                            fit.dest_x,
                            fit.dest_y,
                            fit.dest_w,
                            fit.dest_h,
                            0,
                            0,
                            mw,
                            mh,
                            Some(st.pixels.as_ptr().cast()),
                            &bmi,
                            DIB_RGB_COLORS,
                            windows::Win32::Graphics::Gdi::SRCCOPY,
                        );
                    }
                } else {
                    // SAFETY: fill background when waiting for pixels.
                    unsafe {
                        let _ = FillRect(hdc, &rc, st.bg_brush);
                    }
                }
            }
            // SAFETY: balance BeginPaint.
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (events, mapped) = {
                let st = state_cell.borrow();
                let mapped = if st.events.capacity() > 32 {
                    st.map_lparam(hwnd, lparam)
                } else {
                    None
                };
                (st.events.clone(), mapped)
            };
            // Reserve headroom for button/key/close events under heavy pointer motion.
            if let Some((x, y)) = mapped {
                let _ = events.try_send(ClientEvent::PointerMove { x, y });
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let (button, bit, down) = match msg {
                WM_LBUTTONDOWN => (Button::Left, 1u8, true),
                WM_LBUTTONUP => (Button::Left, 1u8, false),
                WM_RBUTTONDOWN => (Button::Right, 2u8, true),
                WM_RBUTTONUP => (Button::Right, 2u8, false),
                WM_MBUTTONDOWN => (Button::Middle, 4u8, true),
                WM_MBUTTONUP => (Button::Middle, 4u8, false),
                WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                    let is_down = msg == WM_XBUTTONDOWN;
                    if xbtn == 1 {
                        (Button::X1, 8u8, is_down)
                    } else {
                        (Button::X2, 16u8, is_down)
                    }
                }
                _ => unreachable!(),
            };
            // Drop the RefCell borrow before SetCapture / ReleaseCapture because
            // ReleaseCapture synchronously re-enters uac_wnd_proc(WM_CAPTURECHANGED).
            let (events, capture_action, mapped) = {
                let mut st = state_cell.borrow_mut();
                let prev_mask = st.buttons_down;
                let capture_action = if down {
                    st.buttons_down |= bit;
                    (prev_mask == 0).then_some(true)
                } else {
                    st.buttons_down &= !bit;
                    (prev_mask != 0 && st.buttons_down == 0).then_some(false)
                };
                let mapped = st.map_lparam(hwnd, lparam);
                (st.events.clone(), capture_action, mapped)
            };

            if capture_action == Some(true) {
                // SAFETY: capture pointer during active button press.
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            }
            if let Some((x, y)) = mapped {
                let _ = events.try_send(ClientEvent::PointerButton { x, y, button, down });
            }
            if capture_action == Some(false) {
                // SAFETY: release local capture after emitting the terminal button UP.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            // SAFETY: wheel coordinates arrive in screen pixels; convert to client pixels.
            let _ =
                unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt).as_bool() };
            let (events, mapped) = {
                let st = state_cell.borrow();
                let (_, fit) = st.client_fit(hwnd);
                let mapped = if st.events.capacity() > 32 {
                    map_client_to_remote(pt.x, pt.y, fit, st.monitor_bounds)
                } else {
                    None
                };
                (st.events.clone(), mapped)
            };
            if let Some((x, y)) = mapped {
                let _ = events.try_send(ClientEvent::PointerWheel {
                    x,
                    y,
                    delta,
                    horizontal: msg == WM_MOUSEHWHEEL,
                });
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            if matches!(vk, 0xAD..=0xB3) {
                // Keep hardware volume and media transport keys strictly local.
                // SAFETY: delegate unmodified message to DefWindowProcW.
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let alt_held = (lparam.0 & (1 << 29)) != 0;
            if down && vk == VK_F4.0 && alt_held {
                // Allow local Alt+F4 to trigger WM_CLOSE (which cancels remote UAC cleanly).
                // SAFETY: delegate Alt+F4 to DefWindowProcW.
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            if !matches!(vk, 0x5B | 0x5C) {
                let scan_code = ((lparam.0 >> 16) & 0xFF) as u16;
                let extended = (lparam.0 & (1 << 24)) != 0;
                let events = state_cell.borrow().events.clone();
                let _ = events.try_send(ClientEvent::Key {
                    virtual_key: vk,
                    scan_code,
                    extended,
                    down,
                });
            }
            if vk == VK_MENU.0 || matches!(msg, WM_SYSKEYDOWN | WM_SYSKEYUP) {
                return LRESULT(0);
            }
            LRESULT(0)
        }
        WM_KILLFOCUS | WM_CAPTURECHANGED => {
            let (events, had_buttons) = {
                let mut st = state_cell.borrow_mut();
                let had = st.buttons_down != 0;
                st.buttons_down = 0;
                (st.events.clone(), had)
            };
            if msg == WM_KILLFOCUS || had_buttons {
                let _ = events.try_send(ClientEvent::ReleaseAll);
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: default Win32 window message handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }))
    .unwrap_or(LRESULT(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_preserves_aspect_ratio_and_maps_coordinates_accurately() {
        let fit = compute_viewport(1920, 1200, 3840, 2160);
        assert_eq!(
            fit,
            ViewportFit {
                dest_x: 0,
                dest_y: 60,
                dest_w: 1920,
                dest_h: 1080
            }
        );
        // Top-left of letterboxed image -> remote monitor origin
        assert_eq!(
            map_client_to_remote(0, 60, fit, [-3840, 0, 3840, 2160]),
            Some((-3840, 0))
        );
        // Center of letterboxed image -> center of remote monitor
        let (mx, my) = map_client_to_remote(960, 600, fit, [0, 0, 3840, 2160]).unwrap();
        assert!((mx - 1920).abs() <= 2 && (my - 1080).abs() <= 2);
    }

    #[test]
    fn mouse_click_and_reentrant_capture_release_do_not_panic_or_emit_spurious_release_all() {
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WS_EX_NOACTIVATE, WS_POPUP};

        // SAFETY: register UAC window class on this test thread and create a hidden popup HWND.
        let (hwnd, mut rx) = unsafe {
            let hinstance = GetModuleHandleW(None).unwrap();
            REGISTER_CLASS.call_once(|| {
                let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
                let wc = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(uac_wnd_proc),
                    hInstance: hinstance.into(),
                    hCursor: cursor,
                    lpszClassName: WINDOW_CLASS,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            });

            let (ev_tx, ev_rx) = mpsc::channel::<ClientEvent>(16);
            let bg_brush = CreateSolidBrush(COLORREF(0x00161616));
            let state = Box::new(RefCell::new(WindowState {
                inbox: Arc::new(Mutex::new(VecDeque::new())),
                events: ev_tx,
                monitor_bounds: [0, 0, 1920, 1080],
                pixels: Vec::new(),
                buttons_down: 0,
                shown: true,
                was_foreground_on_close: false,
                prev_foreground: HWND::default(),
                bg_brush,
            }));
            let state_ptr = Box::into_raw(state);
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                WINDOW_CLASS,
                uac_window_title(),
                WS_POPUP,
                0,
                0,
                960,
                540,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .unwrap();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            (hwnd, ev_rx)
        };

        let lparam = LPARAM(((270isize & 0xFFFF) << 16) | (480isize & 0xFFFF));
        // SAFETY: synchronous Win32 message dispatch exercises SetCapture -> ReleaseCapture -> WM_CAPTURECHANGED.
        unsafe {
            let _ = SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lparam));
            let _ = SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(lparam));
        }

        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientEvent::PointerButton {
                button: Button::Left,
                down: true,
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientEvent::PointerButton {
                button: Button::Left,
                down: false,
                ..
            }
        ));
        assert!(rx.try_recv().is_err());

        // External capture loss while a button is held MUST still emit ReleaseAll.
        // SAFETY: sends synthetic input and destroys this test's own isolated HWND.
        unsafe {
            let _ = SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lparam));
            let _ = ReleaseCapture();
            let _ = DestroyWindow(hwnd);
        }
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientEvent::PointerButton {
                button: Button::Left,
                down: true,
                ..
            }
        ));
        assert!(matches!(rx.try_recv().unwrap(), ClientEvent::ReleaseAll));
    }
}
