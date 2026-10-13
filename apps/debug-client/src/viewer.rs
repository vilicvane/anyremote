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
}

thread_local! {
    static EVENTS: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static RELEASING_CAPTURE: Cell<bool> = const { Cell::new(false) };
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

unsafe extern "system" fn window_proc(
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
            // SAFETY: paint validation is paired; DXGI owns the client pixels.
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: all unhandled arguments are passed unchanged to Windows.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

pub struct Viewer {
    hwnd: HWND,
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
            ..Default::default()
        };
        ensure!(
            // SAFETY: the static class/procedure remain live through all owned windows.
            unsafe { RegisterClassW(&class) } != 0,
            "cannot register viewer class"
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
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                960,
                640,
                None,
                None,
                None,
                None,
            )?
        };
        let viewer = Self { hwnd, previous_dpi };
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

    pub fn size(&self) -> Result<[u32; 2]> {
        let mut rect = RECT::default();
        // SAFETY: HWND is owned and remains live through this method.
        unsafe {
            GetClientRect(self.hwnd, &mut rect)?;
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
        let mut rect = RECT {
            right: size[0] as i32,
            bottom: size[1] as i32,
            ..Default::default()
        };
        // SAFETY: calculate the current DPI non-client inset and resize only our window.
        unsafe {
            AdjustWindowRectExForDpi(
                &mut rect,
                WS_OVERLAPPEDWINDOW,
                false,
                WINDOW_EX_STYLE::default(),
                GetDpiForWindow(self.hwnd),
            )?;
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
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
                ClientToScreen(self.hwnd, &mut origin).as_bool(),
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
            let _ = UnregisterClassW(w!("AnyRemoteDebugViewer"), None);
            SetThreadDpiAwarenessContext(self.previous_dpi);
        }
    }
}

pub fn wake(thread_id: u32) {
    // SAFETY: wake has no pointer payload; a late wake after shutdown is harmless.
    unsafe {
        let _ = PostThreadMessageW(thread_id, WAKE, WPARAM(0), LPARAM(0));
    }
}
