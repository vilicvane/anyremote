#![windows_subsystem = "windows"]
#![recursion_limit = "256"]

//! Native EDIT control used to verify real text, selection, caret and IME input.
//! The control keeps Windows' default text/IME handling. This APP implements
//! Ctrl+A as its own Select All command because the standard EDIT control does
//! not provide that accelerator. The remote input protocol does not recognize it.

use std::{
    collections::VecDeque,
    fs,
    mem::size_of,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateFontW, CreateSolidBrush,
            DEFAULT_CHARSET, DEFAULT_PITCH, DEFAULT_QUALITY, DeleteObject, EndPaint, FW_NORMAL,
            FillRect, GetDC, GetMapMode, GetObjectW, GetTextFaceW, GetTextMetricsW, HBRUSH, HFONT,
            InvalidateRect, LOGFONTW, MM_TEXT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC,
            ScreenToClient, SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
            TextOutW,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Controls::{
                BST_HOT, EM_GETSEL, EM_LINESCROLL, EM_REPLACESEL, EM_SCROLL, EM_SCROLLCARET,
                EM_SETLIMITTEXT, EM_SETSEL, WM_MOUSELEAVE,
            },
            HiDpi::{
                AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                GetDpiForWindow, SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetCapture, GetFocus, GetKeyState, SetFocus, VK_CONTROL,
                VK_LBUTTON, VK_MENU, VK_SHIFT,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const EDIT_ID: usize = 100;
const CLEAR_ID: usize = 101;
const TIMER_ID: usize = 1;
const BUTTON_SAMPLE_TIMER_ID: usize = 2;
const BUTTON_SAMPLE_INTERVAL_MS: u32 = 20;
const STATE_DIRTY_MESSAGE: u32 = WM_APP + 21;
const OBSERVER_SUBCLASS_ID: usize = 1;
const BASE_DPI: u32 = 96;
const MIN_CLIENT_DIP: [i32; 2] = [480, 280];

#[derive(Parser)]
struct Arguments {
    /// Exercise the Windows RichEdit TSF implementation.
    #[arg(long)]
    rich_edit: bool,
    /// Three event-driven frameless-window examples, selectable in the APP.
    #[arg(long)]
    frameless_drag_demo: bool,
    #[arg(long)]
    state_file: PathBuf,
    #[arg(long)]
    activate: bool,
    /// Diagnostic only: sample native button state every 20 ms.
    #[arg(long)]
    sample_button_state: bool,
    /// Diagnostic only: publish a state snapshot every 500 ms.
    #[arg(long)]
    poll_state: bool,
}

struct Fixture {
    drag_demo: bool,
    drag_mode: usize,
    mode_buttons: [HWND; 3],
    drag_anchor: Option<(POINT, RECT)>,
    native_move_starts: u64,
    native_move_ends: u64,
    state_file: PathBuf,
    main: HWND,
    edit: HWND,
    clear: HWND,
    label: HWND,
    status: HWND,
    font: HFONT,
    dpi: u32,
    dpi_changes: u64,
    font_rebuilds: u64,
    dpi_events: VecDeque<serde_json::Value>,
    dpi_error: Option<String>,
    ready: bool,
    running: bool,
    change_count: u64,
    click_count: u64,
    button: ButtonObservation,
    sample_button_state: bool,
    poll_state: bool,
    publish_pending: bool,
    last_status: Vec<u16>,
    last_error: Option<String>,
}

#[derive(Default)]
struct ButtonObservation {
    raw: Option<u32>,
    samples: u64,
    event_observations: u64,
    pressed_observations: u64,
    press_transitions: u64,
    release_transitions: u64,
    pressed_since: Option<Instant>,
    longest_observed_hold_ms: u128,
    transitions: VecDeque<serde_json::Value>,
}

impl ButtonObservation {
    fn observe(&mut self, raw: u32, now: Instant, sampled: bool) -> bool {
        if sampled {
            self.samples += 1;
        } else {
            self.event_observations += 1;
        }
        let pressed = raw & BST_PUSHED != 0;
        self.pressed_observations += u64::from(sampled && pressed);
        let previous_pressed = self.raw.is_some_and(|previous| previous & BST_PUSHED != 0);
        if pressed != previous_pressed {
            if pressed {
                self.press_transitions += 1;
                self.pressed_since = Some(now);
            } else {
                self.release_transitions += 1;
                if let Some(start) = self.pressed_since.take() {
                    self.longest_observed_hold_ms = self
                        .longest_observed_hold_ms
                        .max(now.duration_since(start).as_millis());
                }
            }
            if self.transitions.len() == 32 {
                self.transitions.pop_front();
            }
            self.transitions.push_back(json!({
                "unix_time_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
                "pressed": pressed,
                "raw": raw,
                "sample": sampled.then_some(self.samples),
                "event_observation": (!sampled).then_some(self.event_observations),
                "source": if sampled { "diagnostic_timer" } else { "native_event" },
            }));
        }
        let changed = self.raw != Some(raw);
        self.raw = Some(raw);
        changed
    }
}

unsafe fn observe_button(state: *mut Fixture, sampled: bool) -> bool {
    unsafe {
        if !(*state).ready {
            return false;
        }
        let raw = SendMessageW((*state).clear, BM_GETSTATE, None, None).0 as u32;
        (*state).button.observe(raw, Instant::now(), sampled)
    }
}

unsafe fn schedule_publish(state: *mut Fixture) {
    unsafe {
        if !(*state).ready || !(*state).running {
            return;
        }
        // Observe transitions now, including a complete DOWN/UP pair in one
        // native dispatch, while coalescing file I/O into one queued message.
        observe_button(state, false);
        if !(*state).publish_pending {
            (*state).publish_pending = true;
            if PostMessageW(
                Some((*state).main),
                STATE_DIRTY_MESSAGE,
                WPARAM(0),
                LPARAM(0),
            )
            .is_err()
            {
                (*state).publish_pending = false;
            }
        }
    }
}

fn observes_native_message(message: u32) -> bool {
    matches!(
        message,
        WM_SETFOCUS
            | WM_KILLFOCUS
            | WM_CANCELMODE
            | WM_CAPTURECHANGED
            | WM_KEYDOWN
            | WM_KEYUP
            | WM_SYSKEYDOWN
            | WM_SYSKEYUP
            | WM_CHAR
            | WM_SYSCHAR
            | WM_UNICHAR
            | WM_IME_STARTCOMPOSITION
            | WM_IME_COMPOSITION
            | WM_IME_ENDCOMPOSITION
            | WM_IME_CHAR
            | WM_IME_NOTIFY
            | WM_IME_SETCONTEXT
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_LBUTTONDBLCLK
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_RBUTTONDBLCLK
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_MBUTTONDBLCLK
            | WM_MOUSEMOVE
            | WM_MOUSELEAVE
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
            | WM_CUT
            | WM_PASTE
            | WM_CLEAR
            | WM_UNDO
            | WM_SETTEXT
            | EM_SETSEL
            | EM_REPLACESEL
            | EM_SCROLL
            | EM_LINESCROLL
            | EM_SCROLLCARET
            | BM_SETSTATE
            | BM_CLICK
    )
}

unsafe extern "system" fn observe_control(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    reference: usize,
) -> LRESULT {
    unsafe {
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(observe_control), subclass_id);
            return DefSubclassProc(hwnd, message, wparam, lparam);
        }
        let result = DefSubclassProc(hwnd, message, wparam, lparam);
        if observes_native_message(message) {
            schedule_publish(reference as *mut Fixture);
        }
        result
    }
}

fn atomic_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&temporary, path)?;
    Ok(())
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

unsafe fn control_bounds(main: HWND, control: HWND) -> Option<[i32; 4]> {
    unsafe {
        let mut rect = RECT::default();
        GetWindowRect(control, &mut rect).ok()?;
        let mut origin = POINT {
            x: rect.left,
            y: rect.top,
        };
        if !ScreenToClient(main, &mut origin).as_bool() {
            return None;
        }
        Some([
            origin.x,
            origin.y,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ])
    }
}

/// Read the EDIT's font inside its owning process. The result is a description,
/// never a GDI handle that another process would have to dereference.
unsafe fn font_snapshot(edit: HWND) -> serde_json::Value {
    unsafe {
        let font = HFONT(SendMessageW(edit, WM_GETFONT, None, None).0 as *mut _);
        if font.0.is_null() {
            return json!({ "source": "fixture_process", "error": "WM_GETFONT returned no font" });
        }
        let mut logical = LOGFONTW::default();
        if GetObjectW(
            font.into(),
            size_of::<LOGFONTW>() as i32,
            Some((&mut logical as *mut LOGFONTW).cast()),
        ) != size_of::<LOGFONTW>() as i32
        {
            return json!({ "source": "fixture_process", "error": "GetObjectW failed" });
        }
        let dc = GetDC(Some(edit));
        if dc.0.is_null() {
            return json!({ "source": "fixture_process", "error": "GetDC failed" });
        }
        let previous = SelectObject(dc, font.into());
        if previous.0.is_null() || previous.0 as isize == -1 {
            ReleaseDC(Some(edit), dc);
            return json!({ "source": "fixture_process", "error": "SelectObject failed" });
        }
        let mut metrics = TEXTMETRICW::default();
        let measured = GetTextMetricsW(dc, &mut metrics).as_bool();
        let mut selected_face = [0_u16; 64];
        let face_ok = GetTextFaceW(dc, Some(&mut selected_face)) > 0;
        let mapping_mode = GetMapMode(dc);
        SelectObject(dc, previous);
        ReleaseDC(Some(edit), dc);

        let face_name = |text: &[u16]| {
            String::from_utf16_lossy(
                &text[..text
                    .iter()
                    .position(|unit| *unit == 0)
                    .unwrap_or(text.len())],
            )
        };
        json!({
            "source": "fixture_process",
            "control_hwnd": edit.0 as usize,
            "window_dpi": GetDpiForWindow(edit),
            "mapping_mode": mapping_mode.0,
            "metric_units": if mapping_mode == MM_TEXT { "physical_pixels" } else { "logical_units" },
            "logical": {
                "face_name": face_name(&logical.lfFaceName),
                "height": logical.lfHeight,
                "width": logical.lfWidth,
                "weight": logical.lfWeight,
                "italic": logical.lfItalic != 0,
                "underline": logical.lfUnderline != 0,
                "strikeout": logical.lfStrikeOut != 0,
                "charset": logical.lfCharSet.0,
                "quality": logical.lfQuality.0,
            },
            "selected_face_name": face_ok.then(|| face_name(&selected_face)),
            "metrics": measured.then(|| json!({
                "height": metrics.tmHeight,
                "em_height": metrics.tmHeight - metrics.tmInternalLeading,
                "ascent": metrics.tmAscent,
                "descent": metrics.tmDescent,
                "internal_leading": metrics.tmInternalLeading,
                "external_leading": metrics.tmExternalLeading,
                "average_char_width": metrics.tmAveCharWidth,
                "max_char_width": metrics.tmMaxCharWidth,
                "weight": metrics.tmWeight,
                "italic": metrics.tmItalic != 0,
                "charset": metrics.tmCharSet,
            })),
            "error": (!measured).then_some("GetTextMetricsW failed"),
        })
    }
}

unsafe fn publish(state: *mut Fixture) {
    unsafe {
        if !(*state).ready {
            return;
        }
        // Snapshot reads do not add samples or transitions. Native callbacks
        // already observed changes; optional timer samples are counted separately.
        let button_raw = SendMessageW((*state).clear, BM_GETSTATE, None, None).0 as u32;
        let length = GetWindowTextLengthW((*state).edit).max(0) as usize;
        let mut utf16 = vec![0; length + 1];
        let copied = GetWindowTextW((*state).edit, &mut utf16).max(0) as usize;
        utf16.truncate(copied);
        let text = String::from_utf16_lossy(&utf16);
        let mut selection_start = 0_u32;
        let mut selection_end = 0_u32;
        SendMessageW(
            (*state).edit,
            EM_GETSEL,
            Some(WPARAM((&mut selection_start as *mut u32) as usize)),
            Some(LPARAM((&mut selection_end as *mut u32) as isize)),
        );
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let gui_ok = GetGUIThreadInfo(GetCurrentThreadId(), &mut gui).is_ok();
        let caret = if gui_ok && !gui.hwndCaret.0.is_null() {
            let mut screen = POINT {
                x: gui.rcCaret.left,
                y: gui.rcCaret.top,
            };
            let screen_ok = ClientToScreen(gui.hwndCaret, &mut screen).as_bool();
            Some(json!({
                "hwnd": gui.hwndCaret.0 as usize,
                "rect": [gui.rcCaret.left, gui.rcCaret.top, gui.rcCaret.right, gui.rcCaret.bottom],
                "screen_origin": screen_ok.then_some([screen.x, screen.y]),
                "gui_flags": gui.flags.0,
            }))
        } else {
            None
        };
        let mut client = RECT::default();
        let _ = GetClientRect((*state).main, &mut client);
        let edit_bounds = control_bounds((*state).main, (*state).edit);
        let clear_bounds = control_bounds((*state).main, (*state).clear);
        let rectangle = |bounds: Option<[i32; 4]>| {
            bounds.map(|[x, y, width, height]| [x, y, x + width, y + height])
        };
        let value = json!({
            "frameless_drag_demo":(*state).drag_demo,"drag_mode":(*state).drag_mode,
            "native_move_starts":(*state).native_move_starts,"native_move_ends":(*state).native_move_ends,
            "schema_version": 1,
            "unix_time_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
            "pid": std::process::id(),
            "main_hwnd": (*state).main.0 as usize,
            "edit_hwnd": (*state).edit.0 as usize,
            "clear_hwnd": (*state).clear.0 as usize,
            "running": (*state).running,
            "text": text,
            "text_utf16": utf16,
            "selection_start": selection_start,
            "selection_end": selection_end,
            "change_count": (*state).change_count,
            "click_count": (*state).click_count,
            "button_state": {
                "raw": button_raw,
                "pressed": button_raw & BST_PUSHED != 0,
                "focused": button_raw & BST_FOCUS != 0,
                "hot": button_raw & BST_HOT != 0,
                "left_button_down": GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0,
                "capture_hwnd": GetCapture().0 as usize,
            },
            "diagnostic_poll_state": (*state).poll_state,
            "diagnostic_sample_button_state": (*state).sample_button_state,
            "state_poll_interval_ms": (*state).poll_state.then_some(500),
            "button_sample_interval_ms": (*state).sample_button_state.then_some(BUTTON_SAMPLE_INTERVAL_MS),
            "button_samples": (*state).button.samples,
            "button_event_observations": (*state).button.event_observations,
            "button_pressed_observations": (*state).button.pressed_observations,
            "button_press_transitions": (*state).button.press_transitions,
            "button_release_transitions": (*state).button.release_transitions,
            "button_held_observed_ms": (*state).sample_button_state.then(|| (*state).button.pressed_since.map(|start| start.elapsed().as_millis())).flatten(),
            "button_longest_observed_hold_ms": (*state).sample_button_state.then(|| (*state).button.longest_observed_hold_ms.max((*state).button.pressed_since.map_or(0, |start| start.elapsed().as_millis()))),
            "button_transitions": (*state).button.transitions,
            "focus_hwnd": GetFocus().0 as usize,
            "foreground_hwnd": GetForegroundWindow().0 as usize,
            "caret": caret,
            "font": font_snapshot((*state).edit),
            "dpi": GetDpiForWindow((*state).main),
            "layout_dpi": (*state).dpi,
            "dpi_change_count": (*state).dpi_changes,
            "font_rebuild_count": (*state).font_rebuilds,
            "dpi_events": (*state).dpi_events,
            "dpi_error": (*state).dpi_error,
            "minimum_client_dip": MIN_CLIENT_DIP,
            "client_size": [client.right, client.bottom],
            "edit_bounds_client_xywh": edit_bounds,
            "clear_bounds_client_xywh": clear_bounds,
            "edit_rect": rectangle(edit_bounds),
            "clear_button_rect": rectangle(clear_bounds),
            "last_state_error": (*state).last_error,
        });
        (*state).last_error = atomic_json(&(*state).state_file, &value)
            .err()
            .map(|error| format!("{error:#}"));
        let status = wide(&format!(
            "Changes: {}    Clear clicks: {}    UTF-16 units: {}",
            (*state).change_count,
            (*state).click_count,
            copied
        ));
        if status != (*state).last_status {
            let _ = SetWindowTextW((*state).status, PCWSTR(status.as_ptr()));
            (*state).last_status = status;
        }
    }
}

fn dip(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi) + i64::from(BASE_DPI / 2)) / i64::from(BASE_DPI)) as i32
}

unsafe fn create_font(dpi: u32) -> Result<HFONT> {
    let font = unsafe {
        CreateFontW(
            -dip(19, dpi),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            DEFAULT_QUALITY,
            u32::from(DEFAULT_PITCH.0),
            w!("Segoe UI"),
        )
    };
    ensure!(!font.0.is_null(), "create DPI-scaled control font");
    Ok(font)
}

unsafe fn replace_font(state: *mut Fixture, dpi: u32) -> Result<()> {
    unsafe {
        let font = create_font(dpi)?;
        let previous = (*state).font;
        (*state).font = font;
        for control in [
            (*state).label,
            (*state).clear,
            (*state).edit,
            (*state).status,
        ]
        .into_iter()
        .chain((*state).mode_buttons)
        {
            if !control.0.is_null() {
                SendMessageW(
                    control,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
        if !previous.0.is_null() {
            let _ = DeleteObject(previous.into());
        }
        (*state).font_rebuilds += 1;
        Ok(())
    }
}

fn outer_size(client: [i32; 2], dpi: u32) -> Result<[i32; 2]> {
    let mut rect = RECT {
        right: client[0],
        bottom: client[1],
        ..Default::default()
    };
    unsafe {
        AdjustWindowRectExForDpi(
            &mut rect,
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            false,
            WINDOW_EX_STYLE::default(),
            dpi,
        )?;
    }
    Ok([rect.right - rect.left, rect.bottom - rect.top])
}

unsafe fn layout(state: *mut Fixture) {
    unsafe {
        if !(*state).ready {
            return;
        }
        let mut rect = RECT::default();
        if GetClientRect((*state).main, &mut rect).is_err() {
            return;
        }
        let width = rect.right.max(1);
        let height = rect.bottom.max(1);
        let d = |value| dip(value, (*state).dpi);
        let extra = if (*state).drag_demo { d(96) } else { 0 };
        let _ = MoveWindow(
            (*state).label,
            d(16),
            d(16) + extra,
            (width - d(160)).max(1),
            d(50),
            true,
        );
        let _ = MoveWindow(
            (*state).clear,
            (width - d(132)).max(0),
            d(16),
            d(116),
            d(34),
            true,
        );
        let _ = MoveWindow(
            (*state).edit,
            d(16),
            d(76) + extra,
            (width - d(32)).max(1),
            (height - d(132) - extra).max(1),
            true,
        );
        if (*state).drag_demo {
            for (i, button) in (*state).mode_buttons.iter().enumerate() {
                let _ = MoveWindow(
                    *button,
                    d(16) + (i as i32) * (width - d(32)) / 3,
                    d(64),
                    (width - d(48)) / 3,
                    d(32),
                    true,
                );
            }
            let _ = InvalidateRect(Some((*state).main), None, false);
        }
        let _ = MoveWindow(
            (*state).status,
            d(16),
            (height - d(40)).max(0),
            (width - d(32)).max(1),
            d(28),
            true,
        );
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let creation = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, creation.lpCreateParams as isize);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Fixture;
        if state.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        match message {
            WM_NCCALCSIZE if (*state).drag_demo => LRESULT(0),
            WM_NCHITTEST if (*state).drag_demo => {
                let mut p = POINT {
                    x: lparam.0 as u16 as i16 as i32,
                    y: (lparam.0 >> 16) as u16 as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut p);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let d = (*state).dpi;
                let hit = if (*state).drag_mode == 0
                    && p.y >= 0
                    && p.y < dip(56, d)
                    && p.x < r.right - dip(148, d)
                {
                    HTCAPTION
                } else {
                    HTCLIENT
                };
                LRESULT(hit as isize)
            }
            WM_LBUTTONDOWN if (*state).drag_demo => {
                let x = lparam.0 as u16 as i16 as i32;
                let y = (lparam.0 >> 16) as u16 as i16 as i32;
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                if y >= 0 && y < dip(56, (*state).dpi) && x < r.right - dip(148, (*state).dpi) {
                    if (*state).drag_mode == 1 {
                        let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_SYSCOMMAND,
                            WPARAM((SC_MOVE | HTCAPTION) as usize),
                            LPARAM(0),
                        );
                    } else if (*state).drag_mode == 2 {
                        let mut p = POINT::default();
                        let _ = GetCursorPos(&mut p);
                        let _ = GetWindowRect(hwnd, &mut r);
                        (*state).drag_anchor = Some((p, r));
                        windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE if (*state).drag_demo && (*state).drag_anchor.is_some() => {
                let (anchor, r) = (*state).drag_anchor.unwrap();
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left + p.x - anchor.x,
                    r.top + p.y - anchor.y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                schedule_publish(state);
                LRESULT(0)
            }
            WM_LBUTTONUP if (*state).drag_demo => {
                (*state).drag_anchor = None;
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
                schedule_publish(state);
                LRESULT(0)
            }
            WM_ENTERSIZEMOVE if (*state).drag_demo => {
                (*state).native_move_starts += 1;
                schedule_publish(state);
                LRESULT(0)
            }
            WM_EXITSIZEMOVE if (*state).drag_demo => {
                (*state).native_move_ends += 1;
                schedule_publish(state);
                LRESULT(0)
            }
            WM_WINDOWPOSCHANGED if (*state).drag_demo => {
                let result = DefWindowProcW(hwnd, message, wparam, lparam);
                schedule_publish(state);
                result
            }
            WM_PAINT if (*state).drag_demo => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                r.bottom = dip(56, (*state).dpi);
                let brush = CreateSolidBrush(COLORREF(0x58412c));
                FillRect(dc, &r, brush);
                let _ = DeleteObject(brush.into());
                let old = SelectObject(dc, (*state).font.into());
                SetTextColor(dc, COLORREF(0xffffff));
                SetBkMode(dc, TRANSPARENT);
                let labels = [
                    "1. Drag here - native title region",
                    "2. Drag here - APP starts system move",
                    "3. Drag here - APP moves its own window",
                ];
                let text: Vec<u16> = labels[(*state).drag_mode].encode_utf16().collect();
                let _ = TextOutW(dc, dip(16, (*state).dpi), dip(18, (*state).dpi), &text);
                SelectObject(dc, old);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            STATE_DIRTY_MESSAGE => {
                (*state).publish_pending = false;
                publish(state);
                LRESULT(0)
            }
            WM_DPICHANGED if lparam.0 != 0 => {
                // Only Windows display transitions exercise this handler in the
                // lab; scaling a requested rectangle is not proof of new DPI.
                let next = (wparam.0 & 0xffff) as u32;
                let suggested = *(lparam.0 as *const RECT);
                let previous = (*state).dpi;
                let observed = GetDpiForWindow(hwnd);
                if next == 0 || observed != next {
                    (*state).dpi_error = Some(format!(
                        "DPI message {next} does not match actual window DPI {observed}"
                    ));
                    return LRESULT(0);
                }
                (*state).dpi = next;
                (*state).dpi_changes += 1;
                (*state).dpi_error = replace_font(state, next)
                    .err()
                    .map(|error| format!("{error:#}"));
                let moved = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
                if let Err(error) = moved {
                    (*state).dpi_error = Some(error.to_string());
                }
                layout(state);
                let mut actual = RECT::default();
                let _ = GetWindowRect(hwnd, &mut actual);
                if (*state).dpi_events.len() == 16 {
                    (*state).dpi_events.pop_front();
                }
                (*state).dpi_events.push_back(json!({
                    "previous_dpi":previous,"message_dpi":next,"actual_dpi":GetDpiForWindow(hwnd),
                    "suggested_rect":[suggested.left,suggested.top,suggested.right,suggested.bottom],
                    "actual_rect":[actual.left,actual.top,actual.right,actual.bottom],
                    "unix_time_ms":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
                }));
                schedule_publish(state);
                LRESULT(0)
            }
            WM_SIZE => {
                layout(state);
                schedule_publish(state);
                LRESULT(0)
            }
            WM_SETFOCUS if (*state).ready => {
                let _ = SetFocus(Some((*state).edit));
                schedule_publish(state);
                LRESULT(0)
            }
            WM_ACTIVATE | WM_ACTIVATEAPP | WM_KILLFOCUS | WM_CANCELMODE | WM_CAPTURECHANGED => {
                if matches!(message, WM_CANCELMODE | WM_CAPTURECHANGED) {
                    (*state).drag_anchor = None;
                }
                let result = DefWindowProcW(hwnd, message, wparam, lparam);
                schedule_publish(state);
                result
            }
            WM_COMMAND if (*state).ready => {
                let control = wparam.0 & 0xffff;
                let notification = ((wparam.0 >> 16) & 0xffff) as u32;
                if (*state).drag_demo && (200..203).contains(&control) && notification == BN_CLICKED
                {
                    (*state).drag_mode = control - 200;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    schedule_publish(state);
                }
                if control == EDIT_ID && notification == EN_CHANGE {
                    (*state).change_count += 1;
                    schedule_publish(state);
                } else if control == CLEAR_ID && notification == BN_CLICKED {
                    (*state).click_count += 1;
                    let _ = SetWindowTextW((*state).edit, w!(""));
                    let _ = SetFocus(Some((*state).edit));
                    schedule_publish(state);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_ID && (*state).poll_state => {
                publish(state);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == BUTTON_SAMPLE_TIMER_ID && (*state).sample_button_state => {
                if observe_button(state, true) {
                    publish(state);
                }
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                let actual_dpi = GetDpiForWindow(hwnd);
                let dpi = if actual_dpi == 0 {
                    (*state).dpi
                } else {
                    actual_dpi
                };
                if let Ok([x, y]) = outer_size(MIN_CLIENT_DIP.map(|value| dip(value, dpi)), dpi) {
                    info.ptMinTrackSize = POINT { x, y };
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                (*state).running = false;
                publish(state);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                if (*state).poll_state {
                    let _ = KillTimer(Some(hwnd), TIMER_ID);
                }
                if (*state).sample_button_state {
                    let _ = KillTimer(Some(hwnd), BUTTON_SAMPLE_TIMER_ID);
                }
                (*state).running = false;
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn run(args: &Arguments) -> Result<()> {
    ensure!(
        !args.state_file.exists(),
        "state file already exists; choose a new path"
    );
    if let Some(parent) = args
        .state_file
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            .context("set physical pixel DPI mode")?;
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH(6_usize as *mut _), // COLOR_WINDOW + 1.
            lpszClassName: w!("AnyRemoteNativeTextFixture"),
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "register text fixture window class"
        );
        let font = create_font(BASE_DPI)?;
        let mut fixture = Box::new(Fixture {
            drag_demo: args.frameless_drag_demo,
            drag_mode: 0,
            mode_buttons: [HWND::default(); 3],
            drag_anchor: None,
            native_move_starts: 0,
            native_move_ends: 0,
            state_file: args.state_file.clone(),
            main: HWND::default(),
            edit: HWND::default(),
            clear: HWND::default(),
            label: HWND::default(),
            status: HWND::default(),
            font,
            dpi: BASE_DPI,
            dpi_changes: 0,
            font_rebuilds: 1,
            dpi_events: VecDeque::new(),
            dpi_error: None,
            ready: false,
            running: true,
            change_count: 0,
            click_count: 0,
            button: ButtonObservation::default(),
            sample_button_state: args.sample_button_state,
            poll_state: args.poll_state,
            publish_pending: false,
            last_status: Vec::new(),
            last_error: None,
        });
        let state: *mut Fixture = &mut *fixture;
        let result = (|| -> Result<()> {
            (*state).main = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("AnyRemoteNativeTextFixture"),
                w!("AnyRemote Text Input"),
                if args.frameless_drag_demo {
                    WS_POPUP | WS_THICKFRAME | WS_CLIPCHILDREN
                } else {
                    WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN
                },
                120,
                90,
                760,
                520,
                None,
                None,
                Some(instance),
                Some(state.cast()),
            )?;
            let parent = (*state).main;
            if args.frameless_drag_demo {
                for (i, label) in [
                    "1  Native caption",
                    "2  Client-area gesture",
                    "3  APP-managed move",
                ]
                .iter()
                .enumerate()
                {
                    let label = wide(label);
                    (*state).mode_buttons[i] = CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        w!("BUTTON"),
                        PCWSTR(label.as_ptr()),
                        WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                        0,
                        0,
                        1,
                        1,
                        Some(parent),
                        Some(HMENU((200 + i) as *mut _)),
                        Some(instance),
                        None,
                    )?;
                    SendMessageW(
                        (*state).mode_buttons[i],
                        WM_SETFONT,
                        Some(WPARAM((*state).font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            (*state).label = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(
                    "Type through the AnyRemote client.\nLetters, Chinese IME, and selection are supported."
                ),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                Some(instance),
                None,
            )?;
            (*state).clear = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("Clear"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                0,
                0,
                1,
                1,
                Some(parent),
                Some(HMENU(CLEAR_ID as *mut _)),
                Some(instance),
                None,
            )?;
            if args.rich_edit {
                windows::Win32::System::LibraryLoader::LoadLibraryExW(
                    w!("Msftedit.dll"),
                    None,
                    windows::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
                )?;
            }
            (*state).edit = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                if args.rich_edit {
                    w!("RICHEDIT50W")
                } else {
                    w!("EDIT")
                },
                w!(""),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_VSCROLL
                    | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32),
                0,
                0,
                1,
                1,
                Some(parent),
                Some(HMENU(EDIT_ID as *mut _)),
                Some(instance),
                None,
            )?;
            if args.rich_edit {
                SendMessageW(
                    (*state).edit,
                    1228,
                    Some(WPARAM(0x10000)),
                    Some(LPARAM(0x10000)),
                ); // EM_SETEDITSTYLE / SES_USECTF.
            }
            (*state).status = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                Some(instance),
                None,
            )?;
            for control in [
                (*state).label,
                (*state).clear,
                (*state).edit,
                (*state).status,
            ] {
                SendMessageW(
                    control,
                    WM_SETFONT,
                    Some(WPARAM((*state).font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
            SendMessageW(
                (*state).edit,
                EM_SETLIMITTEXT,
                Some(WPARAM(16_384)),
                Some(LPARAM(0)),
            );
            for control in [(*state).edit, (*state).clear] {
                ensure!(
                    SetWindowSubclass(
                        control,
                        Some(observe_control),
                        OBSERVER_SUBCLASS_ID,
                        state as usize
                    )
                    .as_bool(),
                    "install native control event observer"
                );
            }
            (*state).ready = true;
            (*state).dpi = GetDpiForWindow(parent).max(BASE_DPI);
            replace_font(state, (*state).dpi)?;
            let initial = outer_size(
                [dip(744, (*state).dpi), dip(481, (*state).dpi)],
                (*state).dpi,
            )?;
            SetWindowPos(
                parent,
                None,
                0,
                0,
                initial[0],
                initial[1],
                SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
            layout(state);
            if args.poll_state {
                ensure!(
                    SetTimer(Some(parent), TIMER_ID, 500, None) != 0,
                    "start diagnostic state observation timer"
                );
            }
            if args.sample_button_state {
                ensure!(
                    SetTimer(
                        Some(parent),
                        BUTTON_SAMPLE_TIMER_ID,
                        BUTTON_SAMPLE_INTERVAL_MS,
                        None
                    ) != 0,
                    "start diagnostic native button state observation timer"
                );
            }
            let _ = ShowWindow(parent, SW_SHOWNORMAL);
            if args.activate {
                let _ = SetForegroundWindow(parent);
            }
            let _ = SetFocus(Some((*state).edit));
            publish(state);
            let mut message = MSG::default();
            loop {
                let result = GetMessageW(&mut message, None, 0, 0).0;
                ensure!(result >= 0, "text fixture message loop failed");
                if result == 0 {
                    break;
                }
                // A normal APP command, evaluated against this message queue's
                // modifier state before TranslateMessage can emit Ctrl+A text.
                if message.hwnd == (*state).edit
                    && message.message == WM_KEYDOWN
                    && message.wParam.0 == usize::from(b'A')
                    && GetFocus() == (*state).edit
                    && GetKeyState(i32::from(VK_CONTROL.0)) < 0
                    && GetKeyState(i32::from(VK_SHIFT.0)) >= 0
                    && GetKeyState(i32::from(VK_MENU.0)) >= 0
                {
                    SendMessageW((*state).edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                    schedule_publish(state);
                    continue;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            Ok(())
        })();
        if IsWindow(Some((*state).main)).as_bool() {
            let _ = DestroyWindow((*state).main);
        }
        let _ = DeleteObject((*state).font.into());
        result
    }
}

fn main() {
    let args = Arguments::parse();
    if let Err(error) = run(&args) {
        let mut output = args.state_file.as_os_str().to_os_string();
        output.push(format!(".{}.error.json", std::process::id()));
        let _ = fs::write(
            PathBuf::from(output),
            serde_json::to_vec_pretty(&json!({ "error": format!("{error:#}") }))
                .unwrap_or_default(),
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_timers_are_explicitly_opted_in() {
        let default = Arguments::try_parse_from(["fixture", "--state-file", "new.json"]).unwrap();
        assert!(!default.poll_state);
        assert!(!default.sample_button_state);
        let enabled = Arguments::try_parse_from([
            "fixture",
            "--state-file",
            "new.json",
            "--poll-state",
            "--sample-button-state",
        ])
        .unwrap();
        assert!(enabled.poll_state && enabled.sample_button_state);
    }

    #[test]
    fn native_transitions_do_not_claim_timer_samples() {
        let mut button = ButtonObservation::default();
        let now = Instant::now();
        button.observe(0, now, false);
        button.observe(BST_PUSHED, now, false);
        button.observe(0, now, false);
        assert_eq!(
            (button.press_transitions, button.release_transitions),
            (1, 1)
        );
        assert_eq!(button.samples, 0);
        assert_eq!(button.pressed_observations, 0);
        assert_eq!(button.event_observations, 3);
        assert_eq!(button.transitions[0]["source"], "native_event");
    }

    #[test]
    fn diagnostic_samples_do_not_duplicate_native_transitions() {
        let mut button = ButtonObservation::default();
        let now = Instant::now();
        button.observe(BST_PUSHED, now, false);
        button.observe(BST_PUSHED, now, true);
        button.observe(BST_PUSHED, now, true);
        button.observe(0, now, false);
        assert_eq!(
            (button.press_transitions, button.release_transitions),
            (1, 1)
        );
        assert_eq!(button.samples, 2);
        assert_eq!(button.pressed_observations, 2);
    }

    #[test]
    fn snapshot_reads_and_paint_never_schedule_another_snapshot() {
        for message in [
            WM_PAINT,
            WM_ERASEBKGND,
            WM_GETFONT,
            WM_GETTEXT,
            EM_GETSEL,
            BM_GETSTATE,
        ] {
            assert!(!observes_native_message(message));
        }
        for message in [
            WM_LBUTTONDOWN,
            WM_LBUTTONUP,
            WM_CANCELMODE,
            WM_KILLFOCUS,
            EM_SETSEL,
        ] {
            assert!(observes_native_message(message));
        }
    }
}
