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

#[derive(Clone, Default)]
struct State {
    events: u64,
    clicks: u64,
    keys: u64,
    point: [i32; 2],
    last_move: Option<(LPARAM, WPARAM)>,
    last: String,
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
    let lifecycle = matches!(message, WM_CLOSE | WM_DESTROY | WM_NCDESTROY);
    if lifecycle {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_micros())
            .unwrap_or(0);
        eprintln!(
            "{}",
            serde_json::json!({"event":"fixture_lifecycle","stage":"enter","hwnd":hwnd.0 as usize,"message":message,"at_unix_us":at})
        );
    }
    if message == WM_MOUSEMOVE {
        let changed = STATES.with_borrow_mut(|states| {
            let Some(state) = states.get_mut(&(hwnd.0 as usize)) else {
                return false;
            };
            let previous = state.last_move.replace((lparam, wparam));
            previous != Some((lparam, wparam))
        });
        // Windows can synthesize repeated moves during cursor recalculation.
        // They are not new pointer positions and must not animate this fixture.
        if !changed {
            return LRESULT(0);
        }
    }
    if matches!(
        message,
        WM_KEYDOWN
            | WM_KEYUP
            | WM_SYSKEYDOWN
            | WM_SYSKEYUP
            | WM_MOUSEMOVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_XBUTTONDOWN
            | WM_XBUTTONUP
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
    ) {
        STATES.with_borrow_mut(|states| {
            if let Some(state) = states.get_mut(&(hwnd.0 as usize)) {
                state.events += 1;
                if message == WM_KEYDOWN && wparam.0 == 0x87 { state.white = !state.white; }
                if message == WM_LBUTTONDOWN { state.mouse = true; }
                if message == WM_LBUTTONUP { state.mouse = false; }
                if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) { state.keys += 1; }
                if matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN) { state.clicks += 1; }
                state.last = match message {
                    WM_KEYDOWN | WM_SYSKEYDOWN => format!("Key 0x{:02X} DOWN", wparam.0),
                    WM_KEYUP | WM_SYSKEYUP => format!("Key 0x{:02X} UP", wparam.0),
                    WM_LBUTTONDOWN => "Left button DOWN".into(),
                    WM_LBUTTONUP => "Left button UP".into(),
                    WM_RBUTTONDOWN => "Right button DOWN".into(),
                    WM_RBUTTONUP => "Right button UP".into(),
                    WM_MOUSEMOVE => "Pointer moved".into(),
                    WM_MOUSEWHEEL | WM_MOUSEHWHEEL => format!("Wheel {}", (wparam.0 >> 16) as u16 as i16),
                    _ => "Mouse button".into(),
                };
                if matches!(message, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP) {
                    state.point = [i32::from(lparam.0 as u16 as i16), i32::from((lparam.0 >> 16) as u16 as i16)];
                }
                eprintln!("{}", serde_json::json!({"event":"fixture_input","hwnd":hwnd.0 as usize,"message":message,"wparam":wparam.0,"lparam":lparam.0,"count":state.events,"clicks":state.clicks,"keys":state.keys,"point":state.point,"white":state.white}));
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
        // SAFETY: invalidate this owned fixture after clearing its displayed drag state.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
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
            let state = STATES
                .with_borrow(|states| states.get(&(hwnd.0 as usize)).cloned().unwrap_or_default());
            let color = if state.white { 0x00ff_ffff } else { 0 };
            let brush = CreateSolidBrush(COLORREF(color));
            FillRect(dc, &paint.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let receipt = CreateSolidBrush(COLORREF((state.events as u32 & 0xff) | 0x00603000));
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
            let mut client = windows::Win32::Foundation::RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let panel =
                CreateSolidBrush(COLORREF(if state.mouse { 0x00805020 } else { 0x00603020 }));
            // Keep client y=32..110 clear. The acceptance probe at captured
            // pixel (100,100), including the title bar, must remain black/white.
            for (top, bottom) in [(0, 30), (120, client.bottom)] {
                if top < bottom {
                    FillRect(
                        dc,
                        &windows::Win32::Foundation::RECT {
                            left: 28,
                            top,
                            right: client.right,
                            bottom,
                        },
                        panel,
                    );
                }
            }
            let _ = DeleteObject(panel.into());
            let font = GetStockObject(DEFAULT_GUI_FONT);
            let previous_font = SelectObject(dc, font);
            let _ = SetBkMode(dc, TRANSPARENT);
            let _ = SetTextColor(dc, COLORREF(0x00ffffff));
            for (y, text) in [
                (7, "Click or type here  |  F24: black / white".to_owned()),
                (
                    126,
                    format!(
                        "Events: {}   Clicks: {}   Keys: {}",
                        state.events, state.clicks, state.keys
                    ),
                ),
                (
                    147,
                    format!(
                        "Pointer: {}, {}   {}",
                        state.point[0],
                        state.point[1],
                        if state.mouse { "DRAGGING" } else { "released" }
                    ),
                ),
                (
                    168,
                    format!(
                        "Last: {}",
                        if state.last.is_empty() {
                            "waiting for input"
                        } else {
                            &state.last
                        }
                    ),
                ),
            ] {
                let text: Vec<u16> = text.encode_utf16().collect();
                let _ = TextOutW(dc, 34, y, &text);
            }
            let _ = SelectObject(dc, previous_font);
            let _ = EndPaint(hwnd, &paint);
            eprintln!(
                "{}",
                serde_json::json!({"event":"fixture_paint","hwnd":hwnd.0 as usize,"count":state.events,"white":state.white,"paint":[paint.rcPaint.left,paint.rcPaint.top,paint.rcPaint.right,paint.rcPaint.bottom]})
            );
        }
        return LRESULT(0);
    }
    if message == WM_NCDESTROY {
        STATES.with_borrow_mut(|states| {
            states.remove(&(hwnd.0 as usize));
        });
    }
    // SAFETY: unhandled native parameters are passed unchanged to Windows.
    let result = unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    if lifecycle {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_micros())
            .unwrap_or(0);
        eprintln!(
            "{}",
            serde_json::json!({"event":"fixture_lifecycle","stage":"leave","hwnd":hwnd.0 as usize,"message":message,"at_unix_us":at})
        );
    }
    result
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
