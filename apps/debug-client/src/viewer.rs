use crate::attachment_switch::SelectionTarget;
use crate::hit_test::GestureOutcome;
use crate::viewport::{self, Crop, LocalViewport};
use anyhow::{Result, ensure};
use anyremote_input::{Button, RawKey};
use anyremote_session::{WindowHit, WindowInfo, media::VideoHeader};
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
const START_FRAME_GESTURE: u32 = WM_APP + 32;
const MAX_EVENTS: usize = 256;
const MODAL_DEADLINE: usize = 1;
type Service = Box<dyn Fn() -> Option<u32>>;

#[derive(Clone, Copy)]
struct FrameGesture {
    press: u64,
    attachment: u64,
    hit: WindowHit,
    deadline: std::time::Instant,
}

pub enum Event {
    ImeUnavailable,
    Ime(crate::ime::Editor, crate::ime::Edit),
    Key(RawKey),
    Move(SurfacePoint),
    Button(SurfacePoint, Button, bool),
    Wheel(SurfacePoint, i16, bool),
    Focus(bool),
    CaptureLost,
    FrameGesture(u64, GestureOutcome),
    Overflow,
    Close,
    Viewport {
        attachment: u64,
        current: LocalViewport,
    },
    Command(String),
    Action(Action),
}

thread_local! {
    static EVENTS: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static RELEASING_CAPTURE: Cell<bool> = const { Cell::new(false) };
    static EXACT_VIDEO_RESIZE: Cell<bool> = const { Cell::new(false) };
    static SURFACE_EMPTY: Cell<bool> = const { Cell::new(true) };
    static MAPPED_ONLY: Cell<bool> = const { Cell::new(false) };
    static PRESENTED: Cell<Option<Picture>> = const { Cell::new(None) };
    static MODAL_DEPTH: Cell<u32> = const { Cell::new(0) };
    static MAPPED_VIEW: Cell<Option<MappedView>> = const { Cell::new(None) };
    static MODAL_SERVICE: RefCell<Option<Service>> = const { RefCell::new(None) };
    static SERVICING_MODAL: Cell<bool> = const { Cell::new(false) };
    static CHORDED_PRESS: Cell<bool> = const { Cell::new(false) };
    static NEXT_PRESS: Cell<u64> = const { Cell::new(0) };
    static LEFT_PRESS: Cell<Option<(u64, [i32;2])>> = const { Cell::new(None) };
    static FRAME_GESTURE: Cell<Option<FrameGesture>> = const { Cell::new(None) };
}

/// During SC_MOVE / SC_SIZE User32 runs its own event loop. Network and
/// capture wakes target the HWND so that the same bounded session pump still
/// runs there. A timer is armed only for an existing protocol deadline.
pub(crate) struct ModalService;
impl ModalService {
    pub fn install(service: impl Fn() -> Option<u32> + 'static) -> Self {
        MODAL_SERVICE.set(Some(Box::new(service)));
        Self
    }
}
impl Drop for ModalService {
    fn drop(&mut self) {
        MODAL_SERVICE.set(None);
    }
}

fn service_modal(hwnd: HWND) {
    if SERVICING_MODAL.replace(true) {
        return;
    }
    let wait = MODAL_SERVICE.with_borrow(|service| service.as_ref().and_then(|s| s()));
    SERVICING_MODAL.set(false);
    // SAFETY: timer and posted messages belong to the current live native
    // move loop; no application data or external handles cross this boundary.
    unsafe {
        let _ = KillTimer(Some(hwnd), MODAL_DEADLINE);
        match wait {
            None => {
                let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            Some(0) => {
                let _ = PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0));
            }
            Some(u32::MAX) => {}
            Some(delay) if MODAL_DEPTH.get() != 0 => {
                SetTimer(Some(hwnd), MODAL_DEADLINE, delay, None);
            }
            Some(_) => {}
        }
    }
}

#[derive(Clone, Copy)]
struct MappedView {
    attachment: u64,
    dpi: u32,
    last_viewport: Option<LocalViewport>,
}

#[derive(Clone, Copy)]
struct Picture {
    attachment: u64,
    mapping: u64,
    crop: Crop,
}

#[derive(Clone, Copy)]
pub(crate) struct SurfacePoint {
    route: Option<(u64, u64)>,
    point: Option<[i32; 2]>,
    signed: Option<[i32; 2]>,
    pub press: u64,
}

impl SurfacePoint {
    fn capture(hwnd: HWND, local: [i32; 2]) -> Self {
        let picture = PRESENTED.get();
        let extent = client_extent(hwnd).ok();
        Self {
            press: LEFT_PRESS.get().map_or(0, |(press, _)| press),
            route: picture.map(|p| (p.attachment, p.mapping)),
            point: picture.and_then(|p| p.crop.point(local, extent?)),
            signed: picture.and_then(|p| p.crop.signed_point(local, extent?)),
        }
    }
    pub fn in_frame(self, frame: &VideoHeader) -> Option<[i32; 2]> {
        (self.route == Some((frame.attachment, frame.mapping_id)))
            .then_some(self.point)
            .flatten()
    }
    pub fn signed_in_frame(self, frame: &VideoHeader) -> Option<[i32; 2]> {
        (self.route == Some((frame.attachment, frame.mapping_id)))
            .then_some(self.signed)
            .flatten()
    }
}

fn client_extent(hwnd: HWND) -> Result<[u32; 2]> {
    let mut rect = RECT::default();
    // SAFETY: the caller supplies its own live window on the viewer thread.
    unsafe { GetClientRect(hwnd, &mut rect)? };
    Ok([rect.right.max(0) as u32, rect.bottom.max(0) as u32])
}

fn layout_picture(hwnd: HWND) {
    // SAFETY: mapped windows have one owned video child. During creation it
    // may not exist yet. User32 clips the centered child to the parent client.
    unsafe {
        if let Ok(surface) = GetWindow(hwnd, GW_CHILD)
            && let Ok(client) = client_extent(hwnd)
        {
            let size = PRESENTED
                .get()
                .map_or(client, |picture| viewport::fit(picture.crop.size, client));
            let _ = MoveWindow(
                surface,
                ((client[0] - size[0]) / 2) as i32,
                ((client[1] - size[1]) / 2) as i32,
                size[0] as i32,
                size[1] as i32,
                true,
            );
        }
    }
}

fn viewport_changed(hwnd: HWND) {
    if EXACT_VIDEO_RESIZE.get() || MODAL_DEPTH.get() != 0 {
        return;
    }
    let Some(mut view) = MAPPED_VIEW.get() else {
        return;
    };
    let Ok(size) = client_extent(hwnd) else {
        return;
    };
    if size.contains(&0) {
        return;
    }
    let current = LocalViewport {
        size,
        dpi: view.dpi,
    };
    if view.last_viewport != Some(current) {
        view.last_viewport = Some(current);
        MAPPED_VIEW.set(Some(view));
        enqueue(Event::Viewport {
            attachment: view.attachment,
            current,
        });
    }
}

pub(crate) fn enqueue(event: Event) {
    EVENTS.with_borrow_mut(|events| {
        if let Event::Viewport {
            attachment,
            current,
            ..
        } = &event
            && let Some(Event::Viewport {
                attachment: last,
                current: latest,
                ..
            }) = events.back_mut()
            && last == attachment
        {
            *latest = *current;
            return;
        }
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
    if MAPPED_ONLY.get() {
        if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN)
            && crate::hit_test::modifier(wparam.0 as u16)
        {
            CHORDED_PRESS.set(true);
        }
        // SAFETY: these are the unmodified arguments of this surface's window procedure.
        if let Some(result) = unsafe { crate::native_ime::message(hwnd, message, wparam, lparam) } {
            return result;
        }
    }
    match message {
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if let Ok(raw) = RawKey::from_win32_message(message, wparam.0 as u16, lparam.0) {
                enqueue(Event::Key(raw));
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => enqueue(Event::Move(SurfacePoint::capture(hwnd, point(lparam)))),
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
                    if button == Button::Left
                        && crate::hit_test::solo_left(
                            wparam.0,
                            [VK_MENU, VK_LWIN, VK_RWIN]
                                .iter()
                                .any(|key| GetKeyState(i32::from(key.0)) < 0),
                        )
                    {
                        CHORDED_PRESS.set(false);
                        let [x, y] = point(lparam);
                        let mut screen = POINT { x, y };
                        let press = NEXT_PRESS.get().wrapping_add(1).max(1);
                        NEXT_PRESS.set(press);
                        LEFT_PRESS.set(
                            ClientToScreen(hwnd, &mut screen)
                                .as_bool()
                                .then_some((press, [screen.x, screen.y])),
                        );
                    } else {
                        // Chords stay on the input path and cannot initiate a native window drag.
                        if button == Button::Left {
                            LEFT_PRESS.set(None);
                        }
                        CHORDED_PRESS.set(true);
                    }
                } else if wparam.0 & 0x73 == 0 && GetCapture() == hwnd {
                    RELEASING_CAPTURE.set(true);
                    let _ = ReleaseCapture();
                    RELEASING_CAPTURE.set(false);
                }
            }
            enqueue(Event::Button(
                SurfacePoint::capture(hwnd, point(lparam)),
                button,
                down,
            ));
            if !down && button == Button::Left {
                LEFT_PRESS.set(None);
            }
            return LRESULT(1);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let xy = point(lparam);
            let mut local = POINT { x: xy[0], y: xy[1] };
            // SAFETY: Windows supplies physical screen coordinates; the thread is PMv2.
            if unsafe { ScreenToClient(hwnd, &mut local) }.as_bool() {
                enqueue(Event::Wheel(
                    SurfacePoint::capture(hwnd, [local.x, local.y]),
                    (wparam.0 >> 16) as i16,
                    message == WM_MOUSEHWHEEL,
                ));
            }
        }
        WM_SETFOCUS => enqueue(Event::Focus(true)),
        WM_KILLFOCUS => {
            LEFT_PRESS.set(None);
            enqueue(Event::Focus(false));
        }
        WM_CANCELMODE | WM_CAPTURECHANGED if !RELEASING_CAPTURE.get() => {
            LEFT_PRESS.set(None);
            enqueue(Event::CaptureLost);
        }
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
    if MAPPED_ONLY.get() && message == WM_MOVE {
        // SAFETY: the sole child of the mapped window is its owned video HWND.
        if let Ok(surface) = unsafe { GetWindow(hwnd, GW_CHILD) } {
            crate::native_ime::reposition(surface);
        }
    }
    match message {
        START_FRAME_GESTURE => {
            let Some(FrameGesture {
                press,
                attachment,
                hit,
                deadline,
            }) = FRAME_GESTURE.take()
            else {
                return LRESULT(0);
            };
            let mut outcome = GestureOutcome::Cancelled;
            // SAFETY: recheck only our own active mapping and this physical button.
            // A changed focus/attachment is never translated back into a remote DOWN.
            unsafe {
                if std::time::Instant::now() < deadline
                    && MAPPED_VIEW
                        .get()
                        .is_some_and(|v| v.attachment == attachment)
                    && let Ok(surface) = GetWindow(hwnd, GW_CHILD)
                    && GetFocus() == surface
                    && GetForegroundWindow() == hwnd
                {
                    outcome = GestureOutcome::Released;
                    if let Some((held, screen)) = LEFT_PRESS.get()
                        && held == press
                        && GetCapture() == surface
                        && GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                    {
                        let chord = CHORDED_PRESS.get()
                            || [
                                VK_RBUTTON,
                                VK_MBUTTON,
                                VK_XBUTTON1,
                                VK_XBUTTON2,
                                VK_SHIFT,
                                VK_CONTROL,
                                VK_MENU,
                                VK_LWIN,
                                VK_RWIN,
                            ]
                            .iter()
                            .any(|key| GetAsyncKeyState(i32::from(key.0)) < 0);
                        if chord {
                            outcome = GestureOutcome::Chord;
                        } else if let (Some(ht), Ok(x), Ok(y)) = (
                            native_hit(hit),
                            i16::try_from(screen[0]),
                            i16::try_from(screen[1]),
                        ) {
                            enqueue(Event::FrameGesture(press, GestureOutcome::Started));
                            LEFT_PRESS.set(None);
                            RELEASING_CAPTURE.set(true);
                            let _ = ReleaseCapture();
                            RELEASING_CAPTURE.set(false);
                            let packed = u32::from(x as u16) | (u32::from(y as u16) << 16);
                            return DefWindowProcW(
                                hwnd,
                                WM_NCLBUTTONDOWN,
                                WPARAM(ht as usize),
                                LPARAM(packed as i32 as isize),
                            );
                        }
                    }
                }
            }
            enqueue(Event::FrameGesture(press, outcome));
            return LRESULT(0);
        }
        WM_ENTERSIZEMOVE | WM_ENTERMENULOOP if MAPPED_ONLY.get() => {
            let depth = MODAL_DEPTH.get();
            MODAL_DEPTH.set(depth + 1);
            if depth == 0 {
                enqueue(Event::Focus(false));
                service_modal(hwnd);
            }
            return LRESULT(0);
        }
        WAKE if MODAL_DEPTH.get() != 0 => {
            service_modal(hwnd);
            return LRESULT(0);
        }
        WM_TIMER if MODAL_DEPTH.get() != 0 && wparam.0 == MODAL_DEADLINE => {
            service_modal(hwnd);
            return LRESULT(0);
        }
        WM_EXITSIZEMOVE | WM_EXITMENULOOP if MAPPED_ONLY.get() => {
            let depth = MODAL_DEPTH.get().saturating_sub(1);
            MODAL_DEPTH.set(depth);
            if depth != 0 {
                return LRESULT(0);
            }
            viewport_changed(hwnd);
            // SAFETY: release this window's private deadline timer. Resume
            // native input only if the video child still owns keyboard focus.
            unsafe {
                let _ = KillTimer(Some(hwnd), MODAL_DEADLINE);
                if MAPPED_VIEW.get().is_some()
                    && GetWindow(hwnd, GW_CHILD).is_ok_and(|w| GetFocus() == w)
                {
                    enqueue(Event::Focus(true));
                }
            }
            return LRESULT(0);
        }
        WM_SETFOCUS if MAPPED_ONLY.get() => {
            // SAFETY: the video child is the mapped window's sole content.
            unsafe {
                if let Ok(surface) = GetWindow(hwnd, GW_CHILD) {
                    let _ = SetFocus(Some(surface));
                }
            }
        }
        WM_SIZE if MAPPED_ONLY.get() => {
            layout_picture(hwnd);
            if wparam.0 != SIZE_MINIMIZED as usize && MODAL_DEPTH.get() == 0 {
                viewport_changed(hwnd);
            }
        }
        WM_SIZE => ui::layout(hwnd),
        WM_GETMINMAXINFO if !MAPPED_ONLY.get() && !EXACT_VIDEO_RESIZE.get() => {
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
            let previous = EXACT_VIDEO_RESIZE.replace(true);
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
            EXACT_VIDEO_RESIZE.set(previous);
            if MAPPED_ONLY.get() {
                if let Some(mut view) = MAPPED_VIEW.get() {
                    view.dpi = u32::from(wparam.0 as u16).max(1);
                    MAPPED_VIEW.set(Some(view));
                }
                layout_picture(hwnd);
                viewport_changed(hwnd);
            } else {
                ui::update_font(hwnd);
                ui::layout(hwnd);
            }
        }
        WM_COMMAND if !MAPPED_ONLY.get() => {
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

fn native_hit(hit: WindowHit) -> Option<u32> {
    use WindowHit::*;
    Some(match hit {
        Caption => HTCAPTION,
        Left => HTLEFT,
        Right => HTRIGHT,
        Top => HTTOP,
        Bottom => HTBOTTOM,
        TopLeft => HTTOPLEFT,
        TopRight => HTTOPRIGHT,
        BottomLeft => HTBOTTOMLEFT,
        BottomRight => HTBOTTOMRIGHT,
        Client | Other => return None,
    })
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

fn outer_for_client(work: RECT, dpi: u32, extent: [u32; 2]) -> Result<[i32; 2]> {
    let mut frame = RECT::default();
    // SAFETY: use this owned window's actual style to obtain the space for local DWM chrome.
    unsafe {
        AdjustWindowRectExForDpi(
            &mut frame,
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            false,
            WINDOW_EX_STYLE::default(),
            dpi,
        )?;
    }
    let usable = [
        (work.right - work.left - (frame.right - frame.left)).max(1) as u32,
        (work.bottom - work.top - (frame.bottom - frame.top)).max(1) as u32,
    ];
    let fitted = if extent[0] > usable[0] || extent[1] > usable[1] {
        viewport::fit(extent, usable)
    } else {
        extent
    };
    Ok([
        fitted[0] as i32 + frame.right - frame.left,
        fitted[1] as i32 + frame.bottom - frame.top,
    ])
}

pub struct Viewer {
    hwnd: HWND,
    surface: HWND,
    previous_dpi: DPI_AWARENESS_CONTEXT,
}

impl Viewer {
    pub fn new(no_activate: bool, mapped_only: bool) -> Result<Self> {
        MAPPED_ONLY.set(mapped_only);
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
            hbrBackground: if mapped_only {
                // SAFETY: the system owns the stock letterbox brush.
                unsafe { HBRUSH(GetStockObject(BLACK_BRUSH).0) }
            } else {
                HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _)
            },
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
        if mapped_only {
            // SAFETY: the hidden video child and its parent are on this thread.
            unsafe {
                SendMessageW(hwnd, WM_SIZE, None, None);
            }
            return Ok(viewer);
        }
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

    pub fn source_crop(&self, header: &VideoHeader) -> Crop {
        Crop::for_frame(header, MAPPED_ONLY.get())
    }

    pub fn image_rect_to_surface(&self, header: &VideoHeader, rect: [i32; 4]) -> Option<[i32; 4]> {
        self.source_crop(header).local_rect(rect, self.size().ok()?)
    }

    pub fn set_picture(&self, header: &VideoHeader, crop: Crop) {
        let old = PRESENTED.replace(Some(Picture {
            attachment: header.attachment,
            mapping: header.mapping_id,
            crop,
        }));
        if MAPPED_ONLY.get() && old.map(|p| p.crop.size) != Some(crop.size) {
            layout_picture(self.hwnd);
        }
    }

    pub fn configure_mapping(&self, attachment: u64, window: &WindowInfo) -> Result<()> {
        // SAFETY: top-level HWND belongs to this viewer thread and is PMv2.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(1);
        let extent = viewport::local_client_extent(window, dpi);
        let work = work_area(self.hwnd)?;
        let [w, h] = outer_for_client(work, dpi, extent)?;
        MAPPED_VIEW.set(Some(MappedView {
            attachment,
            dpi,
            last_viewport: None,
        }));
        PRESENTED.set(None);
        EXACT_VIDEO_RESIZE.set(true);
        let result = (|| -> Result<()> {
            // SAFETY: position only the new mapping within its chosen monitor's work area.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    work.left + (work.right - work.left - w) / 2,
                    work.top + (work.bottom - work.top - h) / 2,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
            Ok(())
        })();
        EXACT_VIDEO_RESIZE.set(false);
        if result.is_ok() {
            viewport_changed(self.hwnd);
        }
        result
    }

    /// Reopening a failed mapping retries its current viewport at the same
    /// screen location. Ordinary refocus leaves the source untouched.
    pub fn retry_viewport(&self, attachment: u64) {
        if let Some(mut view) = MAPPED_VIEW.get().filter(|v| v.attachment == attachment) {
            view.last_viewport = None;
            MAPPED_VIEW.set(Some(view));
            viewport_changed(self.hwnd);
        }
    }

    /// A remote APP may round or constrain its client extent. Adopt the
    /// actual physical size only for the still-current local viewport.
    pub fn accept_native_size(
        &self,
        attachment: u64,
        requested: LocalViewport,
        actual: [u32; 2],
    ) -> Result<()> {
        let Some(mut view) = MAPPED_VIEW
            .get()
            .filter(|v| v.attachment == attachment && v.last_viewport == Some(requested))
        else {
            return Ok(());
        };
        if actual == requested.size || actual.contains(&0) || MODAL_DEPTH.get() != 0 {
            return Ok(());
        }
        // SAFETY: the current monitor and native frame belong to our own HWND.
        unsafe {
            if IsZoomed(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() {
                return Ok(());
            }
            let work = work_area(self.hwnd)?;
            let [w, h] = outer_for_client(work, view.dpi, actual)?;
            let previous = EXACT_VIDEO_RESIZE.replace(true);
            let result = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            EXACT_VIDEO_RESIZE.set(previous);
            result?;
            view.last_viewport = Some(LocalViewport {
                dpi: view.dpi,
                size: client_extent(self.hwnd)?,
            });
            MAPPED_VIEW.set(Some(view));
        }
        Ok(())
    }

    pub fn title(&self, value: &str) -> Result<()> {
        let text: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        // SAFETY: SetWindowText copies this string during the synchronous call.
        unsafe {
            SetWindowTextW(self.hwnd, windows::core::PCWSTR(text.as_ptr()))?;
        }
        Ok(())
    }

    pub fn show_mapping(&self) {
        // SAFETY: restore/show and request foreground for this process's own
        // window. Windows can decline foreground; clicking still grants focus.
        unsafe {
            let show = if IsIconic(self.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindow(self.hwnd, show);
            let _ = SetForegroundWindow(self.hwnd);
            if GetForegroundWindow() == self.hwnd {
                let _ = SetFocus(Some(self.surface));
            }
        }
    }

    pub fn hide_mapping(&self) {
        LEFT_PRESS.set(None);
        FRAME_GESTURE.set(None);
        MAPPED_VIEW.set(None);
        PRESENTED.set(None);
        // SAFETY: the viewer owns its top-level window on this GUI thread.
        unsafe {
            if MODAL_DEPTH.get() != 0 {
                let _ = PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            if GetCapture() == self.surface {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    pub fn surface_hwnd(&self) -> HWND {
        self.surface
    }

    pub fn has_input_focus(&self) -> bool {
        // SAFETY: this is the owning GUI thread for both HWNDs.
        unsafe { GetFocus() == self.surface && GetForegroundWindow() == self.hwnd }
    }

    pub fn cancel_frame_gesture(&self) {
        FRAME_GESTURE.set(None);
        LEFT_PRESS.set(None);
        // SAFETY: release only capture held by our own video surface. This is
        // an intentional cancellation, including at a viewport transition.
        unsafe {
            if GetCapture() == self.surface {
                let previous = RELEASING_CAPTURE.replace(true);
                let _ = ReleaseCapture();
                RELEASING_CAPTURE.set(previous);
            }
        }
    }

    pub fn frame_gesture(
        &self,
        press: u64,
        attachment: u64,
        hit: WindowHit,
        deadline: std::time::Instant,
    ) -> Result<()> {
        FRAME_GESTURE.set(Some(FrameGesture {
            press,
            attachment,
            hit,
            deadline,
        }));
        // SAFETY: User32 must enter its modal loop after returning to the outer
        // message pump, where the client state is available to native callbacks.
        unsafe {
            PostMessageW(Some(self.hwnd), START_FRAME_GESTURE, WPARAM(0), LPARAM(0))?;
        }
        Ok(())
    }

    pub fn clear_surface(&self) {
        PRESENTED.set(None);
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
        if MAPPED_ONLY.get() {
            return false;
        }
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
        let client = if MAPPED_ONLY.get() {
            size.map(|value| value as i32)
        } else {
            ui::client_extent_for_video(size, dpi)
        };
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

pub fn wake_window(window: isize, owner_thread: u32) {
    let hwnd = HWND(window as *mut _);
    // SAFETY: this message has no payload. The ownership check prevents a
    // late worker wake from targeting a recycled HWND on another GUI thread.
    unsafe {
        if GetWindowThreadProcessId(hwnd, None) == owner_thread {
            let _ = PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use std::rc::Rc;

    #[test]
    fn hidden_mapped_window_services_move_loop_and_commits_one_resize() {
        let viewer = Viewer::new(true, true).unwrap();
        let mut source = test_support::window(true, 1);
        source.geometry.client = [11, 43, 511, 343];
        // SAFETY: the hidden test HWND belongs to this thread.
        source.monitor_dpi = unsafe { GetDpiForWindow(viewer.hwnd) };
        viewer.configure_mapping(10, &source).unwrap();
        assert!(drain().iter().any(|e| matches!(
            e,
            Event::Viewport {
                attachment: 10,
                current: LocalViewport {
                    size: [500, 300],
                    ..
                },
                ..
            }
        )));
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let _handler = ModalService::install(move || {
            count.set(count.get() + 1);
            Some(u32::MAX)
        });
        // SAFETY: messages and resize affect only this hidden, never-activated
        // test HWND. No desktop cursor, keyboard or other process is touched.
        unsafe {
            assert!(!IsWindowVisible(viewer.hwnd).as_bool());
            SendMessageW(viewer.hwnd, WM_ENTERSIZEMOVE, None, None);
            SendMessageW(viewer.hwnd, WAKE, None, None);
            SetWindowPos(
                viewer.hwnd,
                None,
                0,
                0,
                683,
                441,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
            SetWindowPos(
                viewer.hwnd,
                None,
                0,
                0,
                700,
                480,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
            assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
            SendMessageW(viewer.hwnd, WM_EXITSIZEMOVE, None, None);
        }
        assert_eq!(calls.get(), 2);
        let expected = client_extent(viewer.hwnd).unwrap();
        let sizes = drain()
            .into_iter()
            .filter_map(|e| match e {
                Event::Viewport {
                    attachment: 10,
                    current: LocalViewport { size, .. },
                    ..
                } => Some(size),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(sizes, [expected]);
        let view = LocalViewport {
            size: expected,
            dpi: source.monitor_dpi,
        };
        viewer.accept_native_size(11, view, [500, 300]).unwrap();
        assert_eq!(client_extent(viewer.hwnd).unwrap(), expected);
        viewer.accept_native_size(10, view, [500, 300]).unwrap();
        assert_eq!(client_extent(viewer.hwnd).unwrap(), [500, 300]);
        assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
        let mut outside = RECT::default();
        let dpi = source.monitor_dpi + 24;
        // SAFETY: synthetic DPI change affects this hidden owned HWND only.
        unsafe {
            GetWindowRect(viewer.hwnd, &mut outside).unwrap();
            SendMessageW(
                viewer.hwnd,
                WM_DPICHANGED,
                Some(WPARAM(((dpi << 16) | dpi) as usize)),
                Some(LPARAM(&outside as *const RECT as isize)),
            );
        }
        assert!(
            drain()
                .iter()
                .any(|e| matches!(e,Event::Viewport { current, .. }
            if current.dpi==dpi && current.size==[500,300]))
        );
        viewer.retry_viewport(11);
        assert!(!drain().iter().any(|e| matches!(e, Event::Viewport { .. })));
        viewer.retry_viewport(10);
        assert!(drain().iter().any(|e|matches!(e,Event::Viewport{attachment:10,current} if current.dpi==dpi && current.size==[500,300])));
        viewer.hide_mapping();
    }
}
