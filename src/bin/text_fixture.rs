#![windows_subsystem = "windows"]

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
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            CLIP_DEFAULT_PRECIS, ClientToScreen, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
            DEFAULT_QUALITY, DeleteObject, FW_NORMAL, GetDC, GetMapMode, GetObjectW, GetTextFaceW,
            GetTextMetricsW, HBRUSH, HFONT, LOGFONTW, MM_TEXT, OUT_DEFAULT_PRECIS, ReleaseDC,
            ScreenToClient, SelectObject, TEXTMETRICW,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Controls::{BST_HOT, EM_GETSEL, EM_SETLIMITTEXT, EM_SETSEL},
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
                SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetCapture, GetFocus, GetKeyState, SetFocus, VK_CONTROL,
                VK_LBUTTON, VK_MENU, VK_SHIFT,
            },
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

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    state_file: PathBuf,
    #[arg(long)]
    activate: bool,
}

struct Fixture {
    state_file: PathBuf,
    main: HWND,
    edit: HWND,
    clear: HWND,
    label: HWND,
    status: HWND,
    font: HFONT,
    ready: bool,
    running: bool,
    change_count: u64,
    click_count: u64,
    button: ButtonObservation,
    last_error: Option<String>,
}

#[derive(Default)]
struct ButtonObservation {
    raw: Option<u32>,
    samples: u64,
    pressed_observations: u64,
    press_transitions: u64,
    release_transitions: u64,
    pressed_since: Option<Instant>,
    longest_observed_hold_ms: u128,
    transitions: VecDeque<serde_json::Value>,
}

impl ButtonObservation {
    fn observe(&mut self, raw: u32, now: Instant) -> bool {
        self.samples += 1;
        let pressed = raw & BST_PUSHED != 0;
        self.pressed_observations += u64::from(pressed);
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
                "sample": self.samples,
            }));
        }
        let changed = self.raw != Some(raw);
        self.raw = Some(raw);
        changed
    }
}

unsafe fn observe_button(state: *mut Fixture) -> bool {
    unsafe {
        if !(*state).ready {
            return false;
        }
        let raw = SendMessageW((*state).clear, BM_GETSTATE, None, None).0 as u32;
        (*state).button.observe(raw, Instant::now())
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
        // Read current flags for this snapshot, but count observations only on
        // the independent sampling timer. A transition-triggered publish must
        // not double-count one pressed sample as two.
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
            "button_sample_interval_ms": BUTTON_SAMPLE_INTERVAL_MS,
            "button_samples": (*state).button.samples,
            "button_pressed_observations": (*state).button.pressed_observations,
            "button_press_transitions": (*state).button.press_transitions,
            "button_release_transitions": (*state).button.release_transitions,
            "button_held_observed_ms": (*state).button.pressed_since.map(|start| start.elapsed().as_millis()),
            "button_longest_observed_hold_ms": (*state).button.longest_observed_hold_ms.max((*state).button.pressed_since.map_or(0, |start| start.elapsed().as_millis())),
            "button_transitions": (*state).button.transitions,
            "focus_hwnd": GetFocus().0 as usize,
            "foreground_hwnd": GetForegroundWindow().0 as usize,
            "caret": caret,
            "font": font_snapshot((*state).edit),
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
        let _ = SetWindowTextW((*state).status, PCWSTR(status.as_ptr()));
    }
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
        let width = rect.right.max(300);
        let height = rect.bottom.max(220);
        let _ = MoveWindow((*state).label, 16, 16, (width - 160).max(120), 50, true);
        let _ = MoveWindow((*state).clear, width - 132, 16, 116, 34, true);
        let _ = MoveWindow((*state).edit, 16, 76, width - 32, height - 132, true);
        let _ = MoveWindow((*state).status, 16, height - 40, width - 32, 28, true);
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
            WM_SIZE => {
                layout(state);
                publish(state);
                LRESULT(0)
            }
            WM_SETFOCUS if (*state).ready => {
                let _ = SetFocus(Some((*state).edit));
                publish(state);
                LRESULT(0)
            }
            WM_COMMAND if (*state).ready => {
                let control = wparam.0 & 0xffff;
                let notification = ((wparam.0 >> 16) & 0xffff) as u32;
                if control == EDIT_ID && notification == EN_CHANGE {
                    (*state).change_count += 1;
                    publish(state);
                } else if control == CLEAR_ID && notification == BN_CLICKED {
                    (*state).click_count += 1;
                    let _ = SetWindowTextW((*state).edit, w!(""));
                    let _ = SetFocus(Some((*state).edit));
                    publish(state);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_ID => {
                publish(state);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == BUTTON_SAMPLE_TIMER_ID => {
                if observe_button(state) {
                    publish(state);
                }
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: 500, y: 320 };
                LRESULT(0)
            }
            WM_CLOSE => {
                (*state).running = false;
                publish(state);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_ID);
                let _ = KillTimer(Some(hwnd), BUTTON_SAMPLE_TIMER_ID);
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
        let font = CreateFontW(
            -19,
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
        );
        ensure!(!font.0.is_null(), "create control font");
        let mut fixture = Box::new(Fixture {
            state_file: args.state_file.clone(),
            main: HWND::default(),
            edit: HWND::default(),
            clear: HWND::default(),
            label: HWND::default(),
            status: HWND::default(),
            font,
            ready: false,
            running: true,
            change_count: 0,
            click_count: 0,
            button: ButtonObservation::default(),
            last_error: None,
        });
        let state: *mut Fixture = &mut *fixture;
        let result = (|| -> Result<()> {
            (*state).main = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("AnyRemoteNativeTextFixture"),
                w!("AnyRemote Text Input"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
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
            (*state).edit = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                w!("EDIT"),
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
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
            SendMessageW(
                (*state).edit,
                EM_SETLIMITTEXT,
                Some(WPARAM(16_384)),
                Some(LPARAM(0)),
            );
            (*state).ready = true;
            layout(state);
            ensure!(
                SetTimer(Some(parent), TIMER_ID, 500, None) != 0,
                "start state observation timer"
            );
            ensure!(
                SetTimer(
                    Some(parent),
                    BUTTON_SAMPLE_TIMER_ID,
                    BUTTON_SAMPLE_INTERVAL_MS,
                    None
                ) != 0,
                "start native button state observation timer"
            );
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
                    publish(state);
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
