use super::{Event, enqueue};
use crate::attachment_switch::SelectionTarget;
use anyhow::Result;
use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::*,
        UI::{
            Controls::*, HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::GetFocus,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const MAX_LOG_UNITS: usize = 128 * 1024;
const MAX_COMMAND_UNITS: usize = 64 * 1024;
const LIST: usize = 1100;
const EDIT: usize = 1101;
const SEND: usize = 1102;

#[derive(Clone, Copy, Debug)]
pub enum Action {
    List,
    SelectView(SelectionTarget),
    Attach,
    Detach,
    Focus,
    State,
    Keyframe,
    Connect,
    Disconnect,
    ClearLog,
}

const BUTTONS: [(&str, Action); 9] = [
    ("Connect", Action::Connect),
    ("Disconnect", Action::Disconnect),
    ("List views", Action::List),
    ("Attach / switch", Action::Attach),
    ("Detach", Action::Detach),
    ("Focus / input", Action::Focus),
    ("State", Action::State),
    ("Keyframe", Action::Keyframe),
    ("Clear log", Action::ClearLog),
];

#[derive(Clone, Copy)]
struct Handles {
    parent: HWND,
    panel: HWND,
    surface: HWND,
    status: HWND,
    list_label: HWND,
    list: HWND,
    buttons: [HWND; 9],
    command_label: HWND,
    command: HWND,
    send: HWND,
    log_label: HWND,
    log: HWND,
}

struct Ui {
    handles: Handles,
    windows: Vec<SelectionTarget>,
    font: HFONT,
    log_units: usize,
    scroll_offset: i32,
}

thread_local! { static UI: RefCell<Option<Ui>> = const { RefCell::new(None) }; }

fn handles() -> Option<Handles> {
    UI.with_borrow(|ui| ui.as_ref().map(|ui| ui.handles))
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn scale(value: i32, dpi: u32) -> i32 {
    (i64::from(value) * i64::from(dpi) / 96) as i32
}

pub fn client_extent_for_video(size: [u32; 2], dpi: u32) -> [i32; 2] {
    [
        size[0] as i32
            + scale(400, dpi).min((u64::from(size[0]) * 45 / 55) as i32)
            + 3 * scale(12, dpi),
        size[1] as i32 + scale(56, dpi) + scale(12, dpi),
    ]
}

#[derive(Debug, PartialEq, Eq)]
struct Layout {
    surface: [i32; 4],
    panel: [i32; 4],
    status: [i32; 4],
}

fn rectangles(client: [i32; 2], dpi: u32) -> Layout {
    let margin = scale(12, dpi);
    let top = scale(56, dpi);
    let panel_width = scale(400, dpi).min(((client[0] - 3 * margin).max(1) * 45 / 100).max(1));
    let video_width = (client[0] - panel_width - 3 * margin).max(1);
    let height = (client[1] - top - margin).max(1);
    Layout {
        surface: [margin, top, video_width, height],
        panel: [2 * margin + video_width, top, panel_width, height],
        status: [
            margin,
            margin,
            (client[0] - 2 * margin).max(1),
            scale(36, dpi),
        ],
    }
}

fn child(parent: HWND, class: PCWSTR, title: &str, style: WINDOW_STYLE, id: usize) -> Result<HWND> {
    let text = wide(title);
    // SAFETY: strings live for CreateWindowExW; parent and controls belong to the same thread.
    Ok(unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            PCWSTR(text.as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            1,
            1,
            Some(parent),
            Some(HMENU(id as *mut _)),
            None,
            None,
        )?
    })
}

pub fn create(parent: HWND, surface: HWND) -> Result<()> {
    let status = child(
        parent,
        w!("STATIC"),
        "Input paused — attach a window, then click the video to control it.",
        WINDOW_STYLE::default(),
        0,
    )?;
    let panel_class = WNDCLASSW {
        lpfnWndProc: Some(panel_proc),
        lpszClassName: w!("AnyRemoteDebugConsole"),
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _),
        ..Default::default()
    };
    anyhow::ensure!(
        // SAFETY: static procedure/class remain live through the single owned panel.
        unsafe { RegisterClassW(&panel_class) } != 0,
        "cannot register console panel"
    );
    let panel = child(
        parent,
        panel_class.lpszClassName,
        "Protocol console",
        WS_VSCROLL | WS_CLIPCHILDREN,
        0,
    )?;
    // SAFETY: this owned panel needs recursive dialog navigation for its local controls.
    unsafe {
        SetWindowLongPtrW(panel, GWL_EXSTYLE, WS_EX_CONTROLPARENT.0 as isize);
    }
    let list_label = child(
        panel,
        w!("STATIC"),
        "Remote APPs and desktops — select to switch",
        WINDOW_STYLE::default(),
        0,
    )?;
    let list = child(
        panel,
        w!("LISTBOX"),
        "",
        WS_BORDER
            | WS_VSCROLL
            | WS_TABSTOP
            | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
        LIST,
    )?;
    let mut buttons = [HWND::default(); 9];
    for (index, (text, _)) in BUTTONS.iter().enumerate() {
        buttons[index] = child(
            panel,
            w!("BUTTON"),
            text,
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            1000 + index,
        )?;
    }
    let command_label = child(
        panel,
        w!("STATIC"),
        "JSONL command (same protocol as stdin)",
        WINDOW_STYLE::default(),
        0,
    )?;
    let command = child(
        panel,
        w!("EDIT"),
        r#"{"id":1,"cmd":"list"}"#,
        WS_BORDER
            | WS_TABSTOP
            | WS_VSCROLL
            | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32),
        EDIT,
    )?;
    let send = child(
        panel,
        w!("BUTTON"),
        "Send command",
        WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        SEND,
    )?;
    let log_label = child(
        panel,
        w!("STATIC"),
        "Protocol events — local selection does not send remote input",
        WINDOW_STYLE::default(),
        0,
    )?;
    let log = child(
        panel,
        w!("EDIT"),
        "",
        WS_BORDER
            | WS_VSCROLL
            | WS_HSCROLL
            | WS_TABSTOP
            | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_AUTOHSCROLL) as u32),
        0,
    )?;
    // SAFETY: scalar length limits apply to the two owned edit controls.
    unsafe {
        SendMessageW(
            command,
            EM_SETLIMITTEXT,
            Some(WPARAM(MAX_COMMAND_UNITS)),
            None,
        );
        SendMessageW(log, EM_SETLIMITTEXT, Some(WPARAM(MAX_LOG_UNITS)), None);
    }
    UI.with_borrow_mut(|ui| {
        *ui = Some(Ui {
            handles: Handles {
                parent,
                panel,
                surface,
                status,
                list_label,
                list,
                buttons,
                command_label,
                command,
                send,
                log_label,
                log,
            },
            windows: Vec::new(),
            font: HFONT::default(),
            log_units: 0,
            scroll_offset: 0,
        })
    });
    update_font(parent);
    Ok(())
}

pub fn update_font(parent: HWND) {
    let Some(handles) = handles() else {
        return;
    };
    // SAFETY: query our live parent and create a font owned until controls are destroyed/reassigned.
    let font = unsafe {
        CreateFontW(
            -scale(13, GetDpiForWindow(parent)),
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
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    };
    if font.0.is_null() {
        return;
    }
    let controls = [
        handles.status,
        handles.list_label,
        handles.list,
        handles.command_label,
        handles.command,
        handles.send,
        handles.log_label,
        handles.log,
    ];
    // SAFETY: all controls are live, synchronous WM_SETFONT stores this owned font.
    unsafe {
        for hwnd in controls.into_iter().chain(handles.buttons) {
            SendMessageW(
                hwnd,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }
    let old =
        UI.with_borrow_mut(|ui| std::mem::replace(&mut ui.as_mut().expect("UI exists").font, font));
    if !old.0.is_null() {
        // SAFETY: controls no longer reference the old font after synchronous updates.
        unsafe {
            let _ = DeleteObject(old.into());
        }
    }
}

fn place(hwnd: HWND, rectangle: [i32; 4]) {
    // SAFETY: this moves only a live owned child and never activates or changes focus.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            rectangle[0],
            rectangle[1],
            rectangle[2].max(1),
            rectangle[3].max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn layout(parent: HWND) {
    let Some(handles) = handles() else {
        return;
    };
    let mut rect = RECT::default();
    // SAFETY: parent is the live top-level window on this thread.
    let dpi = unsafe {
        if GetClientRect(parent, &mut rect).is_err() {
            return;
        }
        GetDpiForWindow(parent)
    };
    let layout = rectangles([rect.right, rect.bottom], dpi);
    place(handles.surface, layout.surface);
    place(handles.status, layout.status);
    place(handles.panel, layout.panel);
    let height = layout.panel[3];
    let compact = height < scale(560, dpi);
    let gap = scale(if compact { 4 } else { 6 }, dpi);
    let button_height = scale(if compact { 26 } else { 28 }, dpi);
    let label_height = scale(if compact { 18 } else { 20 }, dpi);
    let list_height = if compact {
        scale(60, dpi)
    } else {
        (height / 5).clamp(scale(60, dpi), scale(140, dpi))
    };
    let edit_height = scale(if compact { 36 } else { 52 }, dpi);
    let fixed = 4 * button_height + 3 * label_height + list_height + edit_height + 6 * gap;
    let log_height = (height - fixed).max(scale(64, dpi));
    let content_height = fixed + log_height;
    let old_scroll = UI.with_borrow(|ui| ui.as_ref().map_or(0, |ui| ui.scroll_offset));
    let info = SCROLLINFO {
        cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS | SIF_DISABLENOSCROLL,
        nMin: 0,
        nMax: content_height - 1,
        nPage: height as u32,
        nPos: old_scroll,
        ..Default::default()
    };
    let mut panel_rect = RECT::default();
    // SAFETY: adjust only the owned console scrollbar; native clamping bounds the offset.
    let scroll = unsafe {
        let scroll = SetScrollInfo(handles.panel, SB_VERT, &info, true);
        let _ = GetClientRect(handles.panel, &mut panel_rect);
        scroll
    };
    UI.with_borrow_mut(|ui| {
        if let Some(ui) = ui {
            ui.scroll_offset = scroll;
        }
    });
    let x = 0;
    let mut y = -scroll;
    let width = panel_rect.right.max(1);
    let third = ((width - 2 * gap) / 3).max(1);
    let place_button_row = |buttons: &[HWND], y| {
        for (column, &button) in buttons.iter().enumerate() {
            place(
                button,
                [x + column as i32 * (third + gap), y, third, button_height],
            );
        }
    };
    let (toolbar, actions) = handles.buttons.split_at(3);
    place_button_row(toolbar, y);
    y += button_height + gap;
    place(handles.list_label, [x, y, width, label_height]);
    y += label_height;
    place(handles.list, [x, y, width, list_height]);
    y += list_height + gap;
    for row in actions.chunks(3) {
        place_button_row(row, y);
        y += button_height + gap;
    }
    place(handles.command_label, [x, y, width, label_height]);
    y += label_height;
    place(handles.command, [x, y, width, edit_height]);
    y += edit_height + gap;
    place(handles.send, [x, y, width, button_height]);
    y += button_height + gap;
    place(handles.log_label, [x, y, width, label_height]);
    y += label_height;
    place(handles.log, [x, y, width, log_height]);
}

unsafe extern "system" fn panel_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COMMAND => {
            command(wparam);
            return LRESULT(0);
        }
        WM_VSCROLL => {
            let mut info = SCROLLINFO {
                cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                fMask: SIF_ALL,
                ..Default::default()
            };
            // SAFETY: read this owned scrollbar and its window DPI.
            unsafe {
                if GetScrollInfo(hwnd, SB_VERT, &mut info).is_ok() {
                    let step = scale(24, GetDpiForWindow(hwnd));
                    let next = match SCROLLBAR_COMMAND((wparam.0 & 0xffff) as i32) {
                        SB_LINEUP => info.nPos - step,
                        SB_LINEDOWN => info.nPos + step,
                        SB_PAGEUP => info.nPos - info.nPage as i32,
                        SB_PAGEDOWN => info.nPos + info.nPage as i32,
                        SB_THUMBTRACK | SB_THUMBPOSITION => info.nTrackPos,
                        SB_TOP => info.nMin,
                        SB_BOTTOM => info.nMax,
                        _ => info.nPos,
                    };
                    scroll_to(next);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            if let Some(handles) = handles() {
                // SAFETY: read only the owned panel's current scroll position and DPI.
                let (position, step) = unsafe {
                    (
                        GetScrollPos(handles.panel, SB_VERT),
                        scale(60, GetDpiForWindow(handles.panel)),
                    )
                };
                scroll_to(position - i32::from((wparam.0 >> 16) as i16) * step / 120);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: preserve unhandled local panel messages and their native parameters.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn scroll_to(position: i32) {
    let parent = UI.with_borrow_mut(|ui| {
        ui.as_mut().map(|ui| {
            ui.scroll_offset = position;
            ui.handles.parent
        })
    });
    if let Some(parent) = parent {
        layout(parent);
    }
}

pub fn reveal_focus() {
    let Some(handles) = handles() else {
        return;
    };
    let mut bounds = RECT::default();
    let mut panel = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: inspect only the owned focused control's position, then scroll its local pane.
    unsafe {
        let focus = GetFocus();
        if GetParent(focus).ok() != Some(handles.panel) {
            return;
        }
        if GetWindowRect(focus, &mut bounds).is_err()
            || GetClientRect(handles.panel, &mut panel).is_err()
            || !ClientToScreen(handles.panel, &mut origin).as_bool()
        {
            return;
        }
        let delta = if bounds.top < origin.y {
            bounds.top - origin.y
        } else if bounds.bottom > origin.y + panel.bottom {
            bounds.bottom - origin.y - panel.bottom
        } else {
            0
        };
        if delta != 0 {
            scroll_to(GetScrollPos(handles.panel, SB_VERT) + delta);
        }
    }
}

pub fn command(wparam: WPARAM) {
    let id = wparam.0 & 0xffff;
    let notification = (wparam.0 >> 16) as u16;
    if id == LIST && matches!(notification as u32, LBN_SELCHANGE | LBN_DBLCLK) {
        if let Some(window_id) = selected_view() {
            enqueue(Event::Action(Action::SelectView(window_id)));
        }
        return;
    }
    if notification != BN_CLICKED as u16 {
        return;
    }
    if (1000..1000 + BUTTONS.len()).contains(&id) {
        let action = BUTTONS[id - 1000].1;
        if matches!(action, Action::ClearLog) {
            clear_log();
        }
        enqueue(Event::Action(action));
    } else if id == SEND
        && let Some(handles) = handles()
    {
        let mut text = vec![0u16; MAX_COMMAND_UNITS + 1];
        // SAFETY: output buffer is initialized and bounded to this edit's configured limit.
        let count = unsafe { GetWindowTextW(handles.command, &mut text) };
        let text = String::from_utf16_lossy(&text[..count.max(0) as usize]);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            enqueue(Event::Command(line.to_owned()));
        }
    }
}

pub fn selected_view() -> Option<SelectionTarget> {
    let handles = handles()?;
    // SAFETY: LB_GETCURSEL has no pointer parameters and addresses the owned listbox.
    let selected = unsafe { SendMessageW(handles.list, LB_GETCURSEL, None, None) }.0;
    if selected < 0 {
        return None;
    }
    UI.with_borrow(|ui| ui.as_ref()?.windows.get(selected as usize).copied())
}

pub fn select_view(target: SelectionTarget) {
    let Some(handles) = handles() else {
        return;
    };
    let index = UI.with_borrow(|ui| {
        ui.as_ref()?
            .windows
            .iter()
            .position(|candidate| *candidate == target)
    });
    if let Some(index) = index {
        // SAFETY: the selected index belongs to the owned listbox. LB_SETCURSEL
        // does not send LBN_SELCHANGE, so a protocol reply cannot initiate a switch.
        unsafe {
            SendMessageW(handles.list, LB_SETCURSEL, Some(WPARAM(index)), None);
        }
    }
}

pub fn set_views(windows: Vec<(SelectionTarget, String)>) {
    let Some(handles) = handles() else {
        return;
    };
    let selected = selected_view();
    let selection = selected
        .and_then(|id| windows.iter().position(|(candidate, _)| *candidate == id))
        .unwrap_or(0);
    // SAFETY: the listbox copies each string during SendMessageW; IDs remain in UI-owned storage.
    unsafe {
        SendMessageW(handles.list, WM_SETREDRAW, Some(WPARAM(0)), None);
        SendMessageW(handles.list, LB_RESETCONTENT, None, None);
        for (id, title) in &windows {
            let value = match id {
                SelectionTarget::Window(id) | SelectionTarget::Desktop(id) => id,
            };
            let title = wide(&format!("{value}  {title}"));
            SendMessageW(
                handles.list,
                LB_ADDSTRING,
                None,
                Some(LPARAM(title.as_ptr() as isize)),
            );
        }
        if !windows.is_empty() {
            SendMessageW(handles.list, LB_SETCURSEL, Some(WPARAM(selection)), None);
        }
        SendMessageW(handles.list, WM_SETREDRAW, Some(WPARAM(1)), None);
        let _ = InvalidateRect(Some(handles.list), None, true);
    }
    UI.with_borrow_mut(|ui| {
        if let Some(ui) = ui {
            ui.windows = windows.into_iter().map(|(id, _)| id).collect();
        }
    });
}

pub fn set_status(status: &str) {
    let Some(handles) = handles() else {
        return;
    };
    let status = wide(status);
    // SAFETY: SetWindowTextW synchronously copies the owned, terminated string.
    unsafe {
        let _ = SetWindowTextW(handles.status, PCWSTR(status.as_ptr()));
    }
}

fn clear_log() {
    let Some(handles) = handles() else {
        return;
    };
    // SAFETY: clear only the owned event log without changing its focus.
    unsafe {
        let _ = SetWindowTextW(handles.log, w!(""));
    }
    UI.with_borrow_mut(|ui| {
        if let Some(ui) = ui {
            ui.log_units = 0;
        }
    });
}

pub fn log(line: &str) {
    let Some(handles) = handles() else {
        return;
    };
    let mut text: Vec<u16> = line.encode_utf16().take(MAX_LOG_UNITS / 2 - 2).collect();
    text.extend([13, 10]);
    let count = text.len();
    text.push(0);
    let old = UI.with_borrow(|ui| ui.as_ref().map_or(0, |ui| ui.log_units));
    let trim = if old + count > MAX_LOG_UNITS {
        old.min(MAX_LOG_UNITS / 2)
    } else {
        0
    };
    let mut selection_start = 0u32;
    let mut selection_end = 0u32;
    // SAFETY: all pointer arguments reference live local buffers for synchronous edit messages.
    unsafe {
        let first_line = SendMessageW(handles.log, EM_GETFIRSTVISIBLELINE, None, None).0;
        let mut scroll = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
            ..Default::default()
        };
        let reading_history = GetScrollInfo(handles.log, SB_VERT, &mut scroll).is_ok()
            && i64::from(scroll.nPos) + i64::from(scroll.nPage) <= i64::from(scroll.nMax);
        SendMessageW(
            handles.log,
            EM_GETSEL,
            Some(WPARAM((&mut selection_start as *mut u32) as usize)),
            Some(LPARAM((&mut selection_end as *mut u32) as isize)),
        );
        let selected = selection_start != selection_end;
        let removed_lines = if trim > 0 {
            SendMessageW(handles.log, EM_LINEFROMCHAR, Some(WPARAM(trim)), None).0
        } else {
            0
        };
        if trim > 0 {
            SendMessageW(
                handles.log,
                EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(trim as isize)),
            );
            SendMessageW(
                handles.log,
                EM_REPLACESEL,
                Some(WPARAM(0)),
                Some(LPARAM(w!("").as_ptr() as isize)),
            );
        }
        SendMessageW(
            handles.log,
            EM_SETSEL,
            Some(WPARAM(usize::MAX)),
            Some(LPARAM(-1)),
        );
        SendMessageW(
            handles.log,
            EM_REPLACESEL,
            Some(WPARAM(0)),
            Some(LPARAM(text.as_ptr() as isize)),
        );
        if selected || reading_history {
            SendMessageW(
                handles.log,
                EM_SETSEL,
                Some(WPARAM(selection_start.saturating_sub(trim as u32) as usize)),
                Some(LPARAM(selection_end.saturating_sub(trim as u32) as isize)),
            );
            let now = SendMessageW(handles.log, EM_GETFIRSTVISIBLELINE, None, None).0;
            SendMessageW(
                handles.log,
                EM_LINESCROLL,
                Some(WPARAM(0)),
                Some(LPARAM((first_line - removed_lines).max(0) - now)),
            );
        } else {
            SendMessageW(handles.log, EM_SCROLLCARET, None, None);
        }
    }
    UI.with_borrow_mut(|ui| {
        if let Some(ui) = ui {
            ui.log_units = old - trim + count;
        }
    });
}

pub fn destroy() {
    let ui = UI.with_borrow_mut(Option::take);
    if let Some(ui) = ui {
        // SAFETY: parent/child HWNDs have already been destroyed before this owned font.
        unsafe {
            let _ = DeleteObject(ui.font.into());
            let _ = UnregisterClassW(w!("AnyRemoteDebugConsole"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_video_extent_survives_console_and_dpi_layout() {
        for dpi in [96, 110, 120, 144, 192] {
            for size in [[641, 361], [709, 503], [960, 540]] {
                let extent = client_extent_for_video(size, dpi);
                let layout = rectangles(extent, dpi);
                assert_eq!(&layout.surface[2..], &[size[0] as i32, size[1] as i32]);
                assert!(layout.surface[0] + layout.surface[2] < layout.panel[0]);
                assert!(layout.surface[2] >= layout.panel[2]);
                assert!(layout.panel[0] + layout.panel[2] <= extent[0]);
                assert!(layout.status[1] + layout.status[3] <= layout.surface[1]);
            }
        }
    }
}
