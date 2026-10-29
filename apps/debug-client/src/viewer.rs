use crate::attachment_switch::SelectionTarget;
use anyhow::{Result, ensure};
use anyremote_input::{Button, RawKey};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::*,
        },
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

#[path = "viewer_ui.rs"]
mod ui;
pub use ui::Action;

pub const WAKE: u32 = WM_APP + 31;
const MAX_EVENTS: usize = 256;

pub enum Event {
    Key(RawKey),
    Move([i32; 2]),
    Button([i32; 2], Button, bool),
    Wheel([i32; 2], i16, bool),
    Focus(bool),
    CaptureLost,
    Overflow,
    Close,
    Command(String),
    Action(Action),
}

thread_local! {
    static EVENTS: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static RELEASING_CAPTURE: Cell<bool> = const { Cell::new(false) };
    static EXACT_VIDEO_RESIZE: Cell<bool> = const { Cell::new(false) };
    static SURFACE_EMPTY: Cell<bool> = const { Cell::new(true) };
}

fn enqueue(event: Event) {
    EVENTS.with_borrow_mut(|events| {
        if matches!(event, Event::Move(_)) && matches!(events.back(), Some(Event::Move(_))) {
            events.pop_back();
        }
        if events.len() >= MAX_EVENTS {
            events.clear();
            events.push_back(Event::Overflow);
        }
        events.push_back(event);
    });
}

pub fn drain() -> Vec<Event> {
    EVENTS.with_borrow_mut(|events| events.drain(..).collect())
}

fn point(value: LPARAM) -> [i32; 2] {
    [i32::from(value.0 as i16), i32::from((value.0 >> 16) as i16)]
}

unsafe extern "system" fn surface_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if let Ok(raw) = RawKey::from_win32_message(message, wparam.0 as u16, lparam.0) {
                enqueue(Event::Key(raw));
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => enqueue(Event::Move(point(lparam))),
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let down = matches!(
                message,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Button::Left,
                WM_RBUTTONDOWN | WM_RBUTTONUP => Button::Right,
                WM_MBUTTONDOWN | WM_MBUTTONUP => Button::Middle,
                _ if (wparam.0 >> 16) as u16 == XBUTTON1 => Button::X1,
                _ => Button::X2,
            };
            // SAFETY: capture and focus apply only to this application's window.
            unsafe {
                if down {
                    let _ = SetFocus(Some(hwnd));
                    SetCapture(hwnd);
                } else if wparam.0 & 0x73 == 0 && GetCapture() == hwnd {
                    RELEASING_CAPTURE.set(true);
                    let _ = ReleaseCapture();
                    RELEASING_CAPTURE.set(false);
                }
            }
            enqueue(Event::Button(point(lparam), button, down));
            return LRESULT(1);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let xy = point(lparam);
            let mut local = POINT { x: xy[0], y: xy[1] };
            // SAFETY: Windows supplies physical screen coordinates; the thread is PMv2.
            if unsafe { ScreenToClient(hwnd, &mut local) }.as_bool() {
                enqueue(Event::Wheel(
                    [local.x, local.y],
                    (wparam.0 >> 16) as i16,
                    message == WM_MOUSEHWHEEL,
                ));
            }
        }
        WM_SETFOCUS => enqueue(Event::Focus(true)),
        WM_KILLFOCUS => enqueue(Event::Focus(false)),
        WM_CAPTURECHANGED if !RELEASING_CAPTURE.get() => enqueue(Event::CaptureLost),
        WM_CLOSE => {
            enqueue(Event::Close);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            // SAFETY: paint validation is paired. DXGI owns live video pixels;
            // without an attached image the owned surface paints its empty state.
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                if SURFACE_EMPTY.get() {
                    FillRect(dc, &paint.rcPaint, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                }
                let _ = EndPaint(hwnd, &paint);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: all unhandled arguments are passed unchanged to Windows.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_SIZE => ui::layout(hwnd),
        WM_GETMINMAXINFO if !EXACT_VIDEO_RESIZE.get() => {
            if let Ok(work) = work_area(hwnd) {
                // SAFETY: this message supplies a writable MINMAXINFO for this callback.
                let minimum = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                // SAFETY: query the live owning top-level window's monitor DPI.
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
                minimum.ptMinTrackSize.x =
                    ((800 * u64::from(dpi) / 96) as i32).min(work.right - work.left);
                minimum.ptMinTrackSize.y =
                    ((440 * u64::from(dpi) / 96) as i32).min(work.bottom - work.top);
            }
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            // SAFETY: WM_DPICHANGED provides a live RECT for the duration of this callback.
            let suggested = unsafe { *(lparam.0 as *const RECT) };
            // SAFETY: resize only this owned top-level window to the system's suggested bounds.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            ui::update_font(hwnd);
            ui::layout(hwnd);
        }
        WM_COMMAND => {
            ui::command(wparam);
            return LRESULT(0);
        }
        WM_CLOSE => {
            enqueue(Event::Close);
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: unhandled parent messages retain their original native arguments.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn work_area(hwnd: HWND) -> Result<RECT> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: monitor lookup and correctly sized output are read-only, on a PMv2 thread.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        ensure!(
            GetMonitorInfoW(monitor, &mut info).as_bool(),
            "cannot query monitor work area"
        );
    }
    Ok(info.rcWork)
}

pub struct Viewer {
    hwnd: HWND,
    surface: HWND,
    previous_dpi: DPI_AWARENESS_CONTEXT,
}

impl Viewer {
    pub fn new(no_activate: bool) -> Result<Self> {
        // SAFETY: this thread's DPI context is changed before creating its own window.
        let previous_dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(
            !previous_dpi.0.is_null(),
            "cannot enable physical-pixel DPI context"
        );
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("AnyRemoteDebugViewer"),
            // SAFETY: system arrow resource lives for the process lifetime.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _),
            ..Default::default()
        };
        ensure!(
            // SAFETY: the static class/procedure remain live through all owned windows.
            unsafe { RegisterClassW(&class) } != 0,
            "cannot register viewer class"
        );
        let surface_class = WNDCLASSW {
            lpfnWndProc: Some(surface_proc),
            lpszClassName: w!("AnyRemoteDebugVideoSurface"),
            hCursor: class.hCursor,
            // SAFETY: stock brush lifetime is managed by Windows.
            hbrBackground: unsafe { HBRUSH(GetStockObject(BLACK_BRUSH).0) },
            ..Default::default()
        };
        ensure!(
            // SAFETY: the surface class/procedure remain live until all owned windows close.
            unsafe { RegisterClassW(&surface_class) } != 0,
            "cannot register video surface class"
        );
        // SAFETY: create one owned window; no raw user data or callbacks escape the thread.
        let hwnd = unsafe {
            CreateWindowExW(
                if no_activate {
                    WS_EX_NOACTIVATE
                } else {
                    WINDOW_EX_STYLE::default()
                },
                class.lpszClassName,
                w!("AnyRemote protocol debug viewer"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1280,
                820,
                None,
                None,
                None,
                None,
            )?
        };
        let mut viewer = Self {
            hwnd,
            surface: HWND::default(),
            previous_dpi,
        };
        let work = work_area(hwnd)?;
        // SAFETY: the native window now has its actual monitor DPI, before being shown.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let width = ((1100 * u64::from(dpi) / 96) as i32).min(work.right - work.left);
        let height = ((760 * u64::from(dpi) / 96) as i32).min(work.bottom - work.top);
        // SAFETY: size/center only the new owned window, fitting the current work area.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        // SAFETY: this video child belongs to our top-level window and owning thread.
        viewer.surface = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                surface_class.lpszClassName,
                w!("Remote video — click to control"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                0,
                0,
                1,
                1,
                Some(hwnd),
                None,
                None,
                None,
            )?
        };
        ui::create(hwnd, viewer.surface)?;
        ui::layout(hwnd);
        // SAFETY: explicit show prevents inherited hidden startup state from suppressing the viewer.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(viewer)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn surface_hwnd(&self) -> HWND {
        self.surface
    }

    pub fn clear_surface(&self) {
        SURFACE_EMPTY.set(true);
        // SAFETY: the old swapchain has been dropped; redraw only our child window.
        unsafe {
            let _ = InvalidateRect(Some(self.surface), None, false);
            let _ = UpdateWindow(self.surface);
        }
    }

    pub fn surface_presented(&self) {
        SURFACE_EMPTY.set(false);
    }

    pub fn set_views(&self, windows: Vec<(SelectionTarget, String)>) {
        ui::set_views(windows);
    }

    pub fn selected_view(&self) -> Option<SelectionTarget> {
        ui::selected_view()
    }

    pub fn select_view(&self, target: SelectionTarget) {
        ui::select_view(target);
    }

    pub fn set_status(&self, status: &str) {
        ui::set_status(status);
    }

    pub fn focus_surface(&self) -> Result<()> {
        // SAFETY: focus only this application's video surface; no local input is synthesized.
        unsafe {
            let _ = SetFocus(Some(self.surface));
            ensure!(
                GetFocus() == self.surface,
                "video surface did not acquire focus"
            );
        }
        Ok(())
    }

    /// Handle Tab navigation only in local controls. The video surface keeps raw Tab.
    pub fn local_message(&self, message: &MSG) -> bool {
        // SAFETY: inspect focus and let Windows navigate only our local child controls.
        let handled =
            unsafe { GetFocus() != self.surface && IsDialogMessageW(self.hwnd, message).as_bool() };
        if handled {
            ui::reveal_focus();
        }
        handled
    }

    pub fn size(&self) -> Result<[u32; 2]> {
        let mut rect = RECT::default();
        // SAFETY: HWND is owned and remains live through this method.
        unsafe {
            GetClientRect(self.surface, &mut rect)?;
        }
        Ok([
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ])
    }

    pub fn resize(&self, size: [u32; 2]) -> Result<()> {
        ensure!(
            size.into_iter().all(|n| n > 0 && n <= 16384),
            "invalid viewer size"
        );
        // SAFETY: query DPI of our live top-level window.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let client = ui::client_extent_for_video(size, dpi);
        let mut rect = RECT {
            right: client[0],
            bottom: client[1],
            ..Default::default()
        };
        // SAFETY: calculate the current DPI non-client inset and resize only our window.
        unsafe {
            AdjustWindowRectExForDpi(
                &mut rect,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                false,
                WINDOW_EX_STYLE::default(),
                dpi,
            )?;
            EXACT_VIDEO_RESIZE.set(true);
            let result = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            EXACT_VIDEO_RESIZE.set(false);
            result?;
        }
        Ok(())
    }

    pub fn capture_client_origin(&self) -> Result<[i32; 2]> {
        let mut bounds = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: both outputs are correctly sized native values for the owned window.
        unsafe {
            DwmGetWindowAttribute(
                self.hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut bounds as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )?;
            ensure!(
                ClientToScreen(self.surface, &mut origin).as_bool(),
                "ClientToScreen failed"
            );
        }
        Ok([origin.x - bounds.left, origin.y - bounds.top])
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // SAFETY: the owner thread destroys only its window and restores its prior DPI context.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            ui::destroy();
            let _ = UnregisterClassW(w!("AnyRemoteDebugVideoSurface"), None);
            let _ = UnregisterClassW(w!("AnyRemoteDebugViewer"), None);
            SetThreadDpiAwarenessContext(self.previous_dpi);
        }
    }
}

/// Append a protocol event to the bounded local console without moving focus.
pub fn log(line: &str) {
    ui::log(line);
}

pub fn wake(thread_id: u32) {
    // SAFETY: wake has no pointer payload; a late wake after shutdown is harmless.
    unsafe {
        let _ = PostThreadMessageW(thread_id, WAKE, WPARAM(0), LPARAM(0));
    }
}
