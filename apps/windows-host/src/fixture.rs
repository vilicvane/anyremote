use anyhow::{Result, ensure};
use std::{cell::RefCell, collections::HashMap};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::*,
        UI::{
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

#[derive(Default)]
struct State {
    events: u32,
    mouse: bool,
    white: bool,
}
thread_local! { static STATES: RefCell<HashMap<usize, State>> = RefCell::default(); }

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if matches!(
        message,
        WM_KEYDOWN | WM_KEYUP | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEWHEEL
    ) {
        STATES.with_borrow_mut(|states| {
            if let Some(state) = states.get_mut(&(hwnd.0 as usize)) {
                state.events += 1;
                if message == WM_KEYDOWN && wparam.0 == 0x87 { state.white = !state.white; }
                if message == WM_LBUTTONDOWN { state.mouse = true; }
                if message == WM_LBUTTONUP { state.mouse = false; }
                eprintln!("{}", serde_json::json!({"event":"fixture_input","hwnd":hwnd.0 as usize,"message":message,"wparam":wparam.0,"lparam":lparam.0,"count":state.events}));
            }
        });
        // SAFETY: capture and repaint concern only this fixture's own message-thread window.
        unsafe {
            if message == WM_LBUTTONDOWN {
                SetCapture(hwnd);
            }
            if message == WM_LBUTTONUP {
                let _ = ReleaseCapture();
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        return LRESULT(0);
    }
    if message == WM_CANCELMODE {
        // SAFETY: release this fixture's native capture when disconnect cleanup asks for cancellation.
        unsafe {
            let _ = ReleaseCapture();
        }
        STATES.with_borrow_mut(|states| {
            if let Some(state) = states.get_mut(&(hwnd.0 as usize)) {
                state.mouse = false;
            }
        });
        return LRESULT(0);
    }
    if message == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if message == WM_PAINT {
        // SAFETY: paint/brush lifetimes are paired on the owning window thread.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let (count, white) = STATES.with_borrow(|states| {
                states
                    .get(&(hwnd.0 as usize))
                    .map_or((0, false), |s| (s.events, s.white))
            });
            let color = if white { 0x00ff_ffff } else { 0 };
            let brush = CreateSolidBrush(COLORREF(color));
            FillRect(dc, &paint.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let receipt = CreateSolidBrush(COLORREF((count & 0xff) | 0x00603000));
            FillRect(
                dc,
                &windows::Win32::Foundation::RECT {
                    left: 4,
                    top: 4,
                    right: 24,
                    bottom: 24,
                },
                receipt,
            );
            let _ = DeleteObject(receipt.into());
            let _ = EndPaint(hwnd, &paint);
        }
        return LRESULT(0);
    }
    if message == WM_NCDESTROY {
        STATES.with_borrow_mut(|states| {
            states.remove(&(hwnd.0 as usize));
        });
    }
    // SAFETY: unhandled native parameters are passed unchanged to Windows.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

pub(crate) struct Fixture {
    windows: Vec<HWND>,
}
impl Fixture {
    pub(crate) fn new() -> Result<Self> {
        ensure!(
            std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
            "--fixture is restricted to the dedicated ANYREMOTE-LAB VM"
        );
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            lpszClassName: w!("AnyRemoteHostFixture"),
            ..Default::default()
        };
        ensure!(
            // SAFETY: class/procedure are static and registered until all owned windows are destroyed.
            unsafe { RegisterClassW(&class) } != 0,
            "register host fixture class"
        );
        let mut fixture = Self {
            windows: Vec::new(),
        };
        for index in 0..2 {
            // SAFETY: this creates only a fixture-owned top-level source on its own thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class.lpszClassName,
                    w!("AnyRemote source"),
                    WS_OVERLAPPEDWINDOW,
                    40 + index * 360,
                    80,
                    340,
                    280,
                    None,
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )
            }?;
            fixture.windows.push(hwnd);
            STATES.with_borrow_mut(|states| {
                states.insert(hwnd.0 as usize, State::default());
            });
            super::native::set_title(hwnd, &format!("AnyRemote source {}", index + 1));
            // SAFETY: explicit show handles hidden process-startup flags in the lab runner.
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )?;
                let _ = UpdateWindow(hwnd);
            }
        }
        Ok(fixture)
    }
    pub(crate) fn windows(&self) -> &[HWND] {
        &self.windows
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: host-owned fixtures only; externally authorized applications are never destroyed.
        unsafe {
            for &hwnd in &self.windows {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
            let _ = UnregisterClassW(w!("AnyRemoteHostFixture"), Some(HINSTANCE::default()));
        }
    }
}
