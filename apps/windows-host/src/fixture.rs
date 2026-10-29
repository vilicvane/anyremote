use anyhow::{Context, Result, ensure};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::mpsc,
    thread::JoinHandle,
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::Threading::GetCurrentThreadId,
        UI::{
            Controls::{COMBOBOXINFO, GetComboBoxInfo},
            Input::KeyboardAndMouse::{
                EnableWindow, GetAsyncKeyState, ReleaseCapture, SetCapture, SetFocus,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const SHUTDOWN: u32 = WM_APP + 40;
const ACTION: u32 = WM_APP + 41;
const MENU: usize = 1;
const MODAL: usize = 2;
const NEW_WINDOW: usize = 3;
const TOGGLE: usize = 4;
const CLEAR_FOCUS: usize = 5;
const COMBO: usize = 6;
const MENU_READY: usize = 7;
const COMBO_READY: usize = 8;
const COMBO_CLOSE: usize = 9;
const HIDDEN_CAPTURE: usize = 10;
const HIDDEN_MENU: usize = 11;
const HIDDEN_MENU_CLOSE: usize = 12;
const COMBO_ID: usize = 100;
const MAX_WINDOWS: usize = 8;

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
    owner: Option<usize>,
    closing: bool,
    menu: Option<usize>,
    combo: Option<usize>,
    hidden_for: Option<usize>,
    capture_probe: Option<usize>,
    hidden_menu_for: Option<usize>,
    hidden_menu_result: Option<i32>,
}
thread_local! {
    static STATES: RefCell<HashMap<usize, State>> = RefCell::default();
    static NEXT_WINDOW: Cell<u32> = const { Cell::new(0) };
    static STOPPING: Cell<bool> = const { Cell::new(false) };
    static STANDALONE: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == SHUTDOWN {
        STOPPING.set(true);
        // SAFETY: only this fixture thread's menu and recorded windows are touched.
        unsafe {
            let _ = EndMenu();
            let windows = STATES.with_borrow(|states| states.keys().copied().collect::<Vec<_>>());
            for handle in windows {
                let window = HWND(handle as _);
                if IsWindow(Some(window)).as_bool() {
                    let _ = DestroyWindow(window);
                }
            }
            let _ = DestroyWindow(hwnd);
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }
    if message == ACTION {
        if let Err(error) = action(hwnd, wparam.0) {
            eprintln!(
                "{}",
                serde_json::json!({"event":"fixture_family","action":"error","hwnd":hwnd.0 as usize,"message":format!("{error:#}")})
            );
        }
        return LRESULT(0);
    }
    if message == WM_INITMENUPOPUP {
        // SAFETY: the posted receipt executes in the menu's nested pump, after
        // native layout/capture is established, on this same fixture thread.
        unsafe {
            let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(MENU_READY), LPARAM(0));
        }
    }
    if message == WM_COMMAND && wparam.0 & 0xffff == COMBO_ID {
        let notification = (wparam.0 >> 16) as u32;
        if notification == CBN_SELENDOK {
            let combo = STATES
                .with_borrow(|states| states.get(&(hwnd.0 as usize)).and_then(|state| state.combo));
            if let Some(combo) = combo {
                // SAFETY: the child remains alive through this synchronous notification.
                let selected =
                    unsafe { SendMessageW(HWND(combo as _), CB_GETCURSEL, None, None).0 };
                if let Err(error) = desktop_receipt(
                    hwnd,
                    "combo_selected",
                    serde_json::json!({"selected":selected}),
                ) {
                    eprintln!("fixture combo receipt: {error:#}");
                }
                if selected == 1 {
                    let _ = action(hwnd, TOGGLE);
                }
                // SAFETY: Post only to the fixture-owned window. Defer destruction
                // until the standard control has returned from its notification.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(COMBO_CLOSE), LPARAM(0));
                }
            }
        }
        return LRESULT(0);
    }
    if matches!(message, WM_ENTERMENULOOP | WM_EXITMENULOOP) {
        eprintln!(
            "{}",
            serde_json::json!({"event":"fixture_family","action":if message == WM_ENTERMENULOOP {"menu_enter"} else {"menu_exit"},"hwnd":hwnd.0 as usize})
        );
    }
    let lifecycle = matches!(message, WM_CLOSE | WM_DESTROY | WM_NCDESTROY);
    if lifecycle {
        if message == WM_CLOSE {
            STATES.with_borrow_mut(|states| {
                if let Some(state) = states.get_mut(&(hwnd.0 as usize)) {
                    state.closing = true;
                }
            });
        }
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
        let hidden_capture = STATES.with_borrow(|states| {
            states
                .get(&(hwnd.0 as usize))
                .is_some_and(|state| state.hidden_for.is_some())
        });
        // SAFETY: capture and repaint concern only this fixture's own message-thread window.
        unsafe {
            if message == WM_LBUTTONDOWN {
                if !hidden_capture {
                    let _ = SetFocus(Some(hwnd));
                }
                SetCapture(hwnd);
            }
            if message == WM_LBUTTONUP {
                let _ = ReleaseCapture();
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        if message == WM_LBUTTONDOWN
            && let Err(error) = desktop_receipt(hwnd, "pointer_focus", serde_json::json!({}))
        {
            eprintln!("fixture pointer focus receipt: {error:#}");
        }
        if matches!(message, WM_KEYUP | WM_SYSKEYUP) && matches!(wparam.0, 0x1b | 0x0d) {
            let probe = STATES.with_borrow(|states| {
                states.iter().find_map(|(owner, state)| {
                    let root = state.hidden_menu_for?;
                    let selected = state.hidden_menu_result?;
                    (*owner == hwnd.0 as usize || root == hwnd.0 as usize)
                        .then_some((*owner, selected))
                })
            });
            if let Some((owner, selected)) = probe {
                let owner = HWND(owner as _);
                if let Err(error) = desktop_receipt(
                    owner,
                    "hidden_menu_key_up",
                    serde_json::json!({"receiver":hwnd.0 as usize,"key":wparam.0,"selected":selected}),
                ) {
                    eprintln!("fixture hidden menu UP receipt: {error:#}");
                }
                // SAFETY: restore only this fixture's focus after the real
                // menu-ending UP, never while its remote ownership is held.
                unsafe {
                    let _ = PostMessageW(Some(owner), ACTION, WPARAM(HIDDEN_MENU_CLOSE), LPARAM(0));
                }
            }
        }
        let is_modal = STATES.with_borrow(|states| {
            states
                .get(&(hwnd.0 as usize))
                .is_some_and(|state| state.owner.is_some())
        });
        let command =
            if matches!(message, WM_KEYUP | WM_SYSKEYUP) && (lparam.0 as u64 & (1 << 30)) != 0 {
                match wparam.0 {
                    0x73 if !is_modal => Some(HIDDEN_MENU),    // F4
                    0x74 if !is_modal => Some(HIDDEN_CAPTURE), // F5
                    0x75 if !is_modal => Some(CLEAR_FOCUS),    // F6
                    0x76 if !is_modal => Some(COMBO),          // F7
                    0x77 if !is_modal => Some(MENU),           // F8
                    0x78 if !is_modal => Some(MODAL),          // F9
                    0x79 if !is_modal => Some(NEW_WINDOW),     // F10
                    _ => None,
                }
            } else if message == WM_LBUTTONUP {
                let x = i32::from(lparam.0 as u16 as i16);
                let y = i32::from((lparam.0 >> 16) as u16 as i16);
                if (190..214).contains(&y) && !is_modal {
                    match x {
                        34..=102 => Some(MENU),
                        112..=180 => Some(MODAL),
                        190..=258 => Some(NEW_WINDOW),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            };
        // Queue after the actual UP so no held-key/button state crosses the native menu/modal boundary.
        // SAFETY: posts only to the currently executing fixture window.
        unsafe {
            if let Some(command) = command {
                let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(command), LPARAM(0));
            }
            if matches!(message, WM_KEYUP | WM_SYSKEYUP)
                && (wparam.0 == 0x7a || (is_modal && wparam.0 == 0x1b))
            {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            if is_modal && message == WM_LBUTTONUP {
                let x = i32::from(lparam.0 as u16 as i16);
                let y = i32::from((lparam.0 >> 16) as u16 as i16);
                if (34..130).contains(&x) && (190..214).contains(&y) {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            if hidden_capture && message == WM_LBUTTONUP {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        return LRESULT(0);
    }
    if message == WM_CANCELMODE {
        // SAFETY: release this fixture's native capture when disconnect cleanup asks for cancellation.
        unsafe {
            let _ = ReleaseCapture();
            if STATES.with_borrow(|states| {
                states
                    .get(&(hwnd.0 as usize))
                    .is_some_and(|state| state.hidden_for.is_some())
            }) {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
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
        // SAFETY: DefWindowProc also cancels Windows' native menu tracking;
        // the fixture's own drag display was cleared above.
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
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
            let actions = if state.owner.is_some() {
                "Close (Esc)"
            } else {
                "Menu F8     Modal F9     New F10"
            };
            let _ = TextOutW(dc, 34, 194, &actions.encode_utf16().collect::<Vec<_>>());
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
        let state = STATES.with_borrow_mut(|states| states.remove(&(hwnd.0 as usize)));
        if state.is_some() && STANDALONE.get() && STATES.with_borrow(|states| states.is_empty()) {
            // SAFETY: the standalone APP exits only after its own last source
            // window has closed. The embedded fixture retains its old lifetime.
            unsafe {
                PostQuitMessage(0);
            }
        }
        if let Some(state) = state {
            if let Some(root) = state.hidden_for {
                STATES.with_borrow_mut(|states| {
                    if let Some(root) = states.get_mut(&root) {
                        root.capture_probe = None;
                    }
                });
            }
            eprintln!(
                "{}",
                serde_json::json!({"event":"fixture_family","action":"destroyed","hwnd":hwnd.0 as usize,"owner":state.owner,"kind":if state.hidden_for.is_some(){"hidden_capture"}else if state.hidden_menu_for.is_some(){"hidden_menu"}else if state.owner.is_some(){"modal"}else{"top_level"}})
            );
            if let Some(owner) = state.owner.filter(|owner| {
                !STOPPING.get()
                    && STATES
                        .with_borrow(|states| states.get(owner).is_some_and(|state| !state.closing))
            }) {
                // SAFETY: this owner is still a live non-closing fixture on the current UI thread.
                unsafe {
                    let owner = HWND(owner as _);
                    let _ = EnableWindow(owner, true);
                    let _ = SetForegroundWindow(owner);
                    let _ = SetFocus(Some(owner));
                }
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"fixture_family","action":"owner_enabled","hwnd":owner,"enabled":true})
                );
            }
        }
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

fn create_window(owner: Option<HWND>, activate: bool) -> Result<HWND> {
    ensure!(
        STATES.with_borrow(|states| states.len()) < MAX_WINDOWS,
        "fixture window limit reached"
    );
    let ordinal = NEXT_WINDOW.get() + 1;
    NEXT_WINDOW.set(ordinal);
    let title = if owner.is_some() {
        format!("AnyRemote modal {ordinal}")
    } else {
        format!("AnyRemote source {ordinal}")
    };
    let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let mut position = POINT {
        x: 40 + ((ordinal - 1) % 3) as i32 * 360,
        y: 80 + ((ordinal - 1) / 3) as i32 * 60,
    };
    // SAFETY: owner, if supplied, is a live fixture on this same UI thread.
    unsafe {
        if let Some(owner) = owner {
            position = POINT { x: 24, y: 120 };
            ensure!(
                ClientToScreen(owner, &mut position).as_bool(),
                "locate modal owner"
            );
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("AnyRemoteHostFixture"),
            windows::core::PCWSTR(title.as_ptr()),
            if owner.is_some() {
                WS_POPUP | WS_CAPTION | WS_SYSMENU
            } else {
                WS_OVERLAPPEDWINDOW
            },
            position.x,
            position.y,
            340,
            280,
            owner,
            None,
            Some(HINSTANCE::default()),
            None,
        )?;
        STATES.with_borrow_mut(|states| {
            states.insert(
                hwnd.0 as usize,
                State {
                    owner: owner.map(|owner| owner.0 as usize),
                    ..Default::default()
                },
            );
        });
        if let Some(owner) = owner {
            let _ = EnableWindow(owner, false);
            eprintln!(
                "{}",
                serde_json::json!({"event":"fixture_family","action":"owner_enabled","hwnd":owner.0 as usize,"enabled":false})
            );
        }
        if let Err(error) = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        ) {
            let _ = DestroyWindow(hwnd);
            return Err(error.into());
        }
        let _ = UpdateWindow(hwnd);
        if activate {
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
        eprintln!(
            "{}",
            serde_json::json!({"event":"fixture_family","action":"created","hwnd":hwnd.0 as usize,"owner":owner.map(|owner|owner.0 as usize),"kind":if owner.is_some(){"modal"}else{"top_level"},"ordinal":ordinal})
        );
        Ok(hwnd)
    }
}

unsafe extern "system" fn combo_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    owner: usize,
) -> LRESULT {
    // SAFETY: both subclasses are installed only on this fixture's standard
    // controls and removed before destruction. Default processing remains intact.
    unsafe {
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(combo_procedure), id);
        }
        let result = DefSubclassProc(hwnd, message, wparam, lparam);
        if message == WM_LBUTTONUP {
            let owner = HWND(owner as _);
            if let Ok(combo) = GetDlgItem(Some(owner), COMBO_ID as i32)
                && SendMessageW(combo, CB_GETDROPPEDSTATE, None, None).0 != 0
            {
                // This receipt follows the actual opening UP, rather than the
                // earlier CBN_DROPDOWN notification on DOWN.
                let _ = PostMessageW(Some(owner), ACTION, WPARAM(COMBO_READY), LPARAM(0));
            }
        }
        result
    }
}

fn desktop_receipt(hwnd: HWND, action: &str, details: serde_json::Value) -> Result<()> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: reads only this fixture UI thread and fixed native button codes.
    unsafe {
        GetGUIThreadInfo(GetCurrentThreadId(), &mut info)?;
        eprintln!(
            "{}",
            serde_json::json!({"event":"fixture_desktop","action":action,"hwnd":hwnd.0 as usize,
                "focus":info.hwndFocus.0 as usize,"foreground":GetForegroundWindow().0 as usize,
                "capture":info.hwndCapture.0 as usize,"left_down":GetAsyncKeyState(1)<0,
                "menu_owner":info.hwndMenuOwner.0 as usize,"menu_mode":info.flags.contains(GUI_INMENUMODE),
                "right_down":GetAsyncKeyState(2)<0,"details":details})
        );
    }
    Ok(())
}

fn screen_rect(hwnd: HWND, rect: RECT) -> Result<[i32; 4]> {
    let mut start = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut end = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    // SAFETY: both points and the fixture-owned control remain live during queries.
    unsafe {
        ensure!(
            ClientToScreen(hwnd, &mut start).as_bool(),
            "locate fixture control start"
        );
        ensure!(
            ClientToScreen(hwnd, &mut end).as_bool(),
            "locate fixture control end"
        );
    }
    Ok([start.x, start.y, end.x, end.y])
}

fn hidden_menu(root: HWND) -> Result<()> {
    struct Probe {
        owner: HWND,
        root: HWND,
        menu: HMENU,
        keep_owner: bool,
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            let owned = STATES.with_borrow(|states| {
                states
                    .get(&(self.owner.0 as usize))
                    .is_some_and(|state| state.hidden_menu_for == Some(self.root.0 as usize))
            });
            // SAFETY: this exact recorded helper and menu were created below.
            // Owner shutdown may already have destroyed the helper.
            unsafe {
                if owned && !self.keep_owner {
                    let _ = DestroyWindow(self.owner);
                }
                let _ = DestroyMenu(self.menu);
            }
        }
    }
    // SAFETY: the menu and hidden owner exist only on this fixture UI thread.
    // Foreground permission is attempted normally, with its real result logged.
    unsafe {
        ensure!(
            STATES.with_borrow(|states| !states
                .values()
                .any(|state| state.hidden_menu_for == Some(root.0 as usize))),
            "hidden menu probe already exists"
        );
        let menu = CreatePopupMenu()?;
        let owner = match CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("AnyRemoteHostFixture"),
            w!("AnyRemote hidden menu owner"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(root),
            None,
            None,
            None,
        ) {
            Ok(owner) => owner,
            Err(error) => {
                let _ = DestroyMenu(menu);
                return Err(error.into());
            }
        };
        STATES.with_borrow_mut(|states| {
            states.insert(
                owner.0 as usize,
                State {
                    hidden_menu_for: Some(root.0 as usize),
                    menu: Some(menu.0 as usize),
                    ..Default::default()
                },
            );
        });
        let mut probe = Probe {
            owner,
            root,
            menu,
            keep_owner: false,
        };
        AppendMenuW(
            menu,
            MF_STRING,
            TOGGLE,
            w!("Close menu without opening a window"),
        )?;
        let mut point = POINT { x: 34, y: 150 };
        ensure!(
            ClientToScreen(root, &mut point).as_bool(),
            "locate hidden-owner menu"
        );
        let granted = SetForegroundWindow(owner).as_bool();
        desktop_receipt(
            root,
            "hidden_menu_open",
            serde_json::json!({"owner":owner.0 as usize,"foreground_granted":granted}),
        )?;
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD).0,
            point.x,
            point.y,
            owner,
            None,
        )
        .0;
        let live = STATES.with_borrow(|states| {
            states
                .get(&(root.0 as usize))
                .is_some_and(|state| !state.closing)
                && states.contains_key(&(owner.0 as usize))
        });
        if live && !STOPPING.get() {
            STATES.with_borrow_mut(|states| {
                if let Some(state) = states.get_mut(&(owner.0 as usize)) {
                    state.menu = None;
                    state.hidden_menu_result = Some(selected);
                }
            });
            desktop_receipt(
                owner,
                "hidden_menu_returned",
                serde_json::json!({"selected":selected,"root":root.0 as usize,"visible":IsWindowVisible(owner).as_bool()}),
            )?;
            // Keep the hidden foreground owner alive after the native menu
            // has ended. Its real Esc/Enter UP performs deferred recovery.
            probe.keep_owner = true;
        }
    }
    Ok(())
}

fn action(hwnd: HWND, command: usize) -> Result<()> {
    if STOPPING.get() {
        return Ok(());
    }
    match command {
        HIDDEN_MENU => hidden_menu(hwnd)?,
        HIDDEN_MENU_CLOSE => {
            let pending = STATES.with_borrow(|states| {
                let state = states.get(&(hwnd.0 as usize))?;
                Some((state.hidden_menu_for?, state.hidden_menu_result?))
            });
            if let Some((root, selected)) = pending {
                // SAFETY: this exact retained helper and root belong to this
                // fixture thread. Recovery follows its native terminating UP.
                unsafe {
                    DestroyWindow(hwnd)?;
                    let live = STATES.with_borrow(|states| {
                        states.get(&root).is_some_and(|state| !state.closing)
                    });
                    if live && !STOPPING.get() {
                        let root = HWND(root as _);
                        let _ = SetForegroundWindow(root);
                        let _ = SetFocus(Some(root));
                        desktop_receipt(
                            root,
                            "hidden_menu_closed",
                            serde_json::json!({"selected":selected}),
                        )?;
                    }
                }
            }
        }
        HIDDEN_CAPTURE => {
            ensure!(
                STATES.with_borrow(|states| states
                    .get(&(hwnd.0 as usize))
                    .is_some_and(|state| state.capture_probe.is_none())),
                "hidden capture probe already exists"
            );
            let mut origin = POINT { x: 0, y: 0 };
            // SAFETY: a hidden owned top-level models an application's capture
            // helper. It shares the foreground fixture thread, never activates,
            // and is destroyed on actual UP, cancellation or owner shutdown.
            unsafe {
                ensure!(
                    ClientToScreen(hwnd, &mut origin).as_bool(),
                    "locate hidden capture helper"
                );
                let hidden = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    w!("AnyRemoteHostFixture"),
                    w!("AnyRemote hidden capture helper"),
                    WS_POPUP,
                    origin.x,
                    origin.y,
                    200,
                    110,
                    Some(hwnd),
                    None,
                    None,
                    None,
                )?;
                STATES.with_borrow_mut(|states| {
                    states
                        .get_mut(&(hwnd.0 as usize))
                        .expect("live fixture")
                        .capture_probe = Some(hidden.0 as usize);
                    states.insert(
                        hidden.0 as usize,
                        State {
                            hidden_for: Some(hwnd.0 as usize),
                            ..Default::default()
                        },
                    );
                });
                SetCapture(hidden);
                desktop_receipt(
                    hwnd,
                    "hidden_capture_ready",
                    serde_json::json!({"helper":hidden.0 as usize,"visible":IsWindowVisible(hidden).as_bool(),"minimized":IsIconic(hidden).as_bool()}),
                )?;
            }
        }
        CLEAR_FOCUS => {
            // SAFETY: only this fixture thread's own focus changes. No window
            // is activated and no input is injected by this test action.
            unsafe {
                let _ = SetFocus(None);
            }
            desktop_receipt(hwnd, "focus_cleared", serde_json::json!({}))?;
        }
        COMBO => {
            ensure!(
                STATES.with_borrow(|states| states
                    .get(&(hwnd.0 as usize))
                    .is_some_and(|state| state.combo.is_none())),
                "fixture combo already exists"
            );
            // SAFETY: standard child control belongs to this fixture; its client
            // y=122 placement leaves the black/white probe region unchanged.
            unsafe {
                let combo = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("COMBOBOX"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
                    34,
                    122,
                    230,
                    100,
                    Some(hwnd),
                    Some(HMENU(COMBO_ID as _)),
                    None,
                    None,
                )?;
                STATES.with_borrow_mut(|states| {
                    states
                        .get_mut(&(hwnd.0 as usize))
                        .expect("live fixture")
                        .combo = Some(combo.0 as usize)
                });
                for label in [
                    w!("Keep current pixels"),
                    w!("Toggle black / white"),
                    w!("Keep current pixels again"),
                ] {
                    ensure!(
                        SendMessageW(
                            combo,
                            CB_ADDSTRING,
                            None,
                            Some(LPARAM(label.as_ptr() as isize))
                        )
                        .0 >= 0,
                        "populate fixture combo"
                    );
                }
                SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(0)), None);
                let mut info = COMBOBOXINFO {
                    cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
                    ..Default::default()
                };
                GetComboBoxInfo(combo, &mut info)?;
                for control in [combo, info.hwndList] {
                    ensure!(
                        SetWindowSubclass(control, Some(combo_procedure), 1, hwnd.0 as usize)
                            .as_bool(),
                        "observe fixture dropdown UP"
                    );
                }
                desktop_receipt(
                    hwnd,
                    "combo_created",
                    serde_json::json!({"combo":combo.0 as usize,"arrow":screen_rect(combo, info.rcButton)?}),
                )?;
            }
        }
        MENU_READY => {
            let menu = STATES.with_borrow(|states| {
                states
                    .get(&(hwnd.0 as usize))
                    .and_then(|state| state.menu.map(|menu| (menu, state.hidden_menu_for)))
            });
            if let Some((menu, root)) = menu {
                let mut item = RECT::default();
                // SAFETY: the menu remains alive inside its native nested loop.
                let visible = unsafe {
                    GetMenuItemRect(Some(hwnd), HMENU(menu as _), 0, &mut item)?;
                    IsWindowVisible(hwnd).as_bool()
                };
                desktop_receipt(
                    hwnd,
                    if root.is_some() {
                        "hidden_menu_ready"
                    } else {
                        "menu_ready"
                    },
                    serde_json::json!({"item":[item.left,item.top,item.right,item.bottom],"root":root,"visible":visible}),
                )?;
            }
        }
        COMBO_READY => {
            let combo = STATES
                .with_borrow(|states| states.get(&(hwnd.0 as usize)).and_then(|state| state.combo))
                .context("fixture combo missing")?;
            let mut info = COMBOBOXINFO {
                cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
                ..Default::default()
            };
            let mut item = RECT::default();
            // SAFETY: the native combo owns this list; its item rectangle is
            // returned to a live local buffer by a synchronous standard message.
            unsafe {
                GetComboBoxInfo(HWND(combo as _), &mut info)?;
                ensure!(
                    SendMessageW(
                        info.hwndList,
                        LB_GETITEMRECT,
                        Some(WPARAM(1)),
                        Some(LPARAM((&mut item as *mut RECT) as isize))
                    )
                    .0 != -1,
                    "locate fixture combo item"
                );
            }
            desktop_receipt(
                hwnd,
                "combo_ready",
                serde_json::json!({"combo":combo,"list":info.hwndList.0 as usize,"item":screen_rect(info.hwndList,item)?}),
            )?;
        }
        COMBO_CLOSE => {
            let combo = STATES.with_borrow_mut(|states| {
                states
                    .get_mut(&(hwnd.0 as usize))
                    .and_then(|state| state.combo.take())
            });
            if let Some(combo) = combo {
                // SAFETY: deferred destruction touches only the fixture-owned child.
                unsafe {
                    DestroyWindow(HWND(combo as _))?;
                    let _ = SetFocus(Some(hwnd));
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                desktop_receipt(hwnd, "combo_closed", serde_json::json!({}))?;
            }
        }
        NEW_WINDOW => {
            create_window(None, true)?;
        }
        MODAL => {
            let existing = STATES.with_borrow(|states| {
                states
                    .iter()
                    .find(|(_, state)| state.owner == Some(hwnd.0 as usize))
                    .map(|(window, _)| *window)
            });
            if let Some(window) = existing {
                // SAFETY: this modal remains recorded on the fixture UI thread.
                unsafe {
                    let _ = SetForegroundWindow(HWND(window as _));
                }
            } else {
                create_window(Some(hwnd), true)?;
            }
        }
        TOGGLE => {
            STATES.with_borrow_mut(|states| {
                if let Some(state) = states.get_mut(&(hwnd.0 as usize)) {
                    state.white = !state.white;
                }
            });
            // SAFETY: repaint the fixture that owns this menu command.
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        MENU => {
            struct Menu(HMENU);
            impl Drop for Menu {
                fn drop(&mut self) {
                    // SAFETY: menu was created here and TrackPopupMenuEx has returned.
                    unsafe {
                        let _ = DestroyMenu(self.0);
                    }
                }
            }
            // SAFETY: native menu and its nested message loop stay on the fixture UI thread.
            // The host native actor is a different thread and can keep processing remote input.
            unsafe {
                let menu = Menu(CreatePopupMenu()?);
                AppendMenuW(menu.0, MF_STRING, TOGGLE, w!("&Toggle black / white"))?;
                AppendMenuW(menu.0, MF_STRING, MODAL, w!("Open &modal dialog"))?;
                AppendMenuW(menu.0, MF_STRING, NEW_WINDOW, w!("&New independent window"))?;
                STATES.with_borrow_mut(|states| {
                    states
                        .get_mut(&(hwnd.0 as usize))
                        .expect("live fixture")
                        .menu = Some(menu.0.0 as usize)
                });
                let mut point = POINT { x: 34, y: 150 };
                ensure!(
                    ClientToScreen(hwnd, &mut point).as_bool(),
                    "locate native menu"
                );
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"fixture_family","action":"menu_open","hwnd":hwnd.0 as usize,"point":[point.x,point.y]})
                );
                let selected = TrackPopupMenuEx(
                    menu.0,
                    (TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                    point.x,
                    point.y,
                    hwnd,
                    None,
                )
                .0 as usize;
                STATES.with_borrow_mut(|states| {
                    if let Some(state) = states.get_mut(&(hwnd.0 as usize)) {
                        state.menu = None;
                    }
                });
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"fixture_family","action":"menu_selected","hwnd":hwnd.0 as usize,"command":selected})
                );
                if selected != 0 && !STOPPING.get() {
                    action(hwnd, selected)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn window_thread(ready: mpsc::SyncSender<Result<(Vec<usize>, usize)>>, standalone: bool) {
    STANDALONE.set(standalone);
    // Native menus own a nested pump; keeping fixture UI separate from the host
    // actor lets remote commands continue while those menus are open.
    let mut controller_window = None;
    let mut pixels = None;
    let initialized = (|| -> Result<(Vec<usize>, HWND)> {
        // DPI awareness is thread-local; the host actor's guard does not cover this UI thread.
        pixels = Some(crate::native::PhysicalPixels::new()?);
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
        // SAFETY: an invisible message-only controller lets shutdown be dispatched
        // even inside TrackPopupMenuEx's nested pump.
        let controller = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class.lpszClassName,
                w!("AnyRemote fixture controller"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(HINSTANCE::default()),
                None,
            )
        }?;
        controller_window = Some(controller);
        let windows = vec![
            create_window(None, false)?.0 as usize,
            create_window(None, false)?.0 as usize,
        ];
        Ok((windows, controller))
    })();
    match initialized {
        Ok((windows, controller)) => {
            if ready.send(Ok((windows, controller.0 as usize))).is_ok() {
                // SAFETY: conventional GetMessage pump for windows owned by this thread.
                unsafe {
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    }
    STOPPING.set(true);
    // SAFETY: cleanup also covers partial initialization; only this thread's recorded windows.
    unsafe {
        let windows = STATES.with_borrow(|states| states.keys().copied().collect::<Vec<_>>());
        for hwnd in windows {
            if IsWindow(Some(HWND(hwnd as _))).as_bool() {
                let _ = DestroyWindow(HWND(hwnd as _));
            }
        }
        if let Some(controller) =
            controller_window.filter(|window| IsWindow(Some(*window)).as_bool())
        {
            let _ = DestroyWindow(controller);
        }
        let _ = UnregisterClassW(w!("AnyRemoteHostFixture"), Some(HINSTANCE::default()));
    }
    drop(pixels);
}

pub(crate) struct Fixture {
    windows: Vec<HWND>,
    controller: HWND,
    thread: Option<JoinHandle<()>>,
}
impl Fixture {
    pub(crate) fn new() -> Result<Self> {
        Self::start(false)
    }
    pub(crate) fn run_standalone() -> Result<()> {
        let mut fixture = Self::start(true)?;
        fixture
            .thread
            .take()
            .expect("fixture thread initialized")
            .join()
            .map_err(|_| anyhow::anyhow!("fixture UI thread panicked"))
    }
    fn start(standalone: bool) -> Result<Self> {
        ensure!(
            matches!(
                std::env::var("COMPUTERNAME").as_deref(),
                Ok("ANYREMOTE-LAB" | "ANYREMOTE-A9457")
            ),
            "--fixture is restricted to the dedicated AnyRemote lab VMs"
        );
        let (ready, receiver) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("anyremote-fixture".into())
            .spawn(move || window_thread(ready, standalone))?;
        let initialized = receiver
            .recv()
            .context("fixture UI thread stopped before initialization")
            .and_then(|result| result);
        match initialized {
            Ok((windows, controller)) => Ok(Self {
                windows: windows
                    .into_iter()
                    .map(|window| HWND(window as _))
                    .collect(),
                controller: HWND(controller as _),
                thread: Some(thread),
            }),
            Err(error) => {
                let _ = thread.join();
                Err(error)
            }
        }
    }
    pub(crate) fn windows(&self) -> &[HWND] {
        &self.windows
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            if !thread.is_finished() {
                // SAFETY: the controller is owned by this still-running fixture UI thread.
                unsafe {
                    let _ = PostMessageW(Some(self.controller), SHUTDOWN, WPARAM(0), LPARAM(0));
                }
            }
            let _ = thread.join();
        }
    }
}
