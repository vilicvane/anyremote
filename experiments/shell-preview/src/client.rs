//! Native acceptance window. Source content is painted from received BGRA pixels only.

use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Context;
use tokio::sync::{mpsc, oneshot, watch};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::*,
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE},
            Shell::SetCurrentProcessExplicitAppUserModelID,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, w},
};

use crate::preview_popup::PreviewPopup;
use crate::taskbar_hover::{
    HOVER_OPEN, HOVER_WAKE, HoverAnchor, LEFT_BUTTON_DOWN, LEFT_BUTTON_UP, OVER_POPUP,
    decode_mouse_point,
};
use crate::{Command, Update};

const FRAME_READY: u32 = WM_APP + 1;
const DISCONNECTED: u32 = WM_APP + 2;

struct DpiScope(DPI_AWARENESS_CONTEXT);

impl Drop for DpiScope {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct RegisteredClass(HINSTANCE);

impl Drop for RegisteredClass {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(w!("AnyRemoteShellPixelPreview"), Some(self.0)) };
    }
}

struct OwnedWindow(HWND);

impl Drop for OwnedWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.0)).as_bool() {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

struct UpdateTask {
    cancel: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for UpdateTask {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.task.abort();
    }
}

struct State {
    commands: mpsc::Sender<Command>,
    updates: watch::Receiver<Arc<Update>>,
    current: Arc<Update>,
    display_bgra: Vec<u8>,
    background_bgr: [u8; 3],
    notification_pending: Arc<AtomicBool>,
    captured_generation: Option<u64>,
    disconnected: bool,
    closing: bool,
    error: Option<String>,
    owner: HWND,
    anchor: Option<HoverAnchor>,
    popup: Option<PreviewPopup>,
    popup_rect: Option<RECT>,
    hover_open: bool,
    hover_has_frame: bool,
    hover_blocked: bool,
    hover_foreground: HWND,
}

fn contains(rect: RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn hover_contains(button: RECT, popup: Option<RECT>, point: POINT) -> bool {
    contains(button, point)
        || popup.is_some_and(|popup| {
            contains(popup, point)
                || contains(
                    RECT {
                        left: button.left,
                        right: button.right,
                        top: popup.bottom,
                        bottom: button.top,
                    },
                    point,
                )
        })
}

fn background_bgr() -> anyhow::Result<[u8; 3]> {
    let mut brush = LOGBRUSH::default();
    let bytes = unsafe {
        GetObjectW(
            GetStockObject(DKGRAY_BRUSH),
            size_of::<LOGBRUSH>() as i32,
            Some((&mut brush as *mut LOGBRUSH).cast()),
        )
    };
    anyhow::ensure!(
        bytes == size_of::<LOGBRUSH>() as i32 && brush.lbStyle == BS_SOLID,
        "client background must be a solid brush"
    );
    let color = brush.lbColor.0;
    Ok([(color >> 16) as u8, (color >> 8) as u8, color as u8])
}

fn composite_premultiplied(source: &[u8], background: [u8; 3]) -> Vec<u8> {
    let mut display = Vec::with_capacity(source.len());
    for pixel in source.as_chunks::<4>().0 {
        let inverse_alpha = 255 - u16::from(pixel[3]);
        for channel in 0..3 {
            // WGC pixels are premultiplied: multiply only the destination term.
            let value = u16::from(pixel[channel])
                + (u16::from(background[channel]) * inverse_alpha + 127) / 255;
            display.push(value.min(255) as u8);
        }
        display.push(255);
    }
    display
}

fn source_point(
    image: RECT,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    captured: bool,
) -> Option<(i32, i32)> {
    if !captured && (x < image.left || x >= image.right || y < image.top || y >= image.bottom) {
        return None;
    }
    let source_x = ((x - image.left) as i64 * width as i64)
        .div_euclid((image.right - image.left) as i64) as i32;
    let source_y = ((y - image.top) as i64 * height as i64)
        .div_euclid((image.bottom - image.top) as i64) as i32;
    Some((source_x, source_y))
}

impl State {
    fn apply_update(&mut self, update: Arc<Update>) {
        if self.current.capture_timestamp_100ns != update.capture_timestamp_100ns
            || self.current.width != update.width
            || self.current.height != update.height
            || self.current.surface != update.surface
        {
            // Cache only the local presentation. Keep received BGRA and alpha unchanged.
            self.display_bgra = composite_premultiplied(&update.bgra, self.background_bgr);
        }
        self.current = update;
    }

    unsafe fn send(&mut self, window: HWND, command: Command) -> bool {
        if self.closing || self.disconnected {
            return false;
        }
        if let Err(error) = self.commands.try_send(command) {
            self.error = Some(format!("Input channel unavailable: {error}"));
            // Do not silently lose a button release or grow an unbounded task queue.
            // The caller closes the endpoint when run returns; disconnect releases source input.
            unsafe { self.close(window) };
            return false;
        }
        true
    }

    unsafe fn blur(&mut self, window: HWND) {
        self.hover_open = false;
        self.hover_has_frame = false;
        self.popup_rect = None;
        if let Some(popup) = &mut self.popup {
            popup.hide();
        }
        if self.captured_generation.take().is_some() {
            let _ = unsafe { ReleaseCapture() };
        }
        unsafe { self.send(window, Command::Blur) };
    }

    unsafe fn close(&mut self, window: HWND) {
        if self.closing {
            return;
        }
        self.closing = true;
        if let Some(popup) = &mut self.popup {
            popup.hide();
        }
        if let Some(anchor) = &mut self.anchor {
            anchor.suppress(true);
        }
        self.anchor.take();
        self.captured_generation = None;
        let _ = unsafe { ReleaseCapture() };
        // If this fails, endpoint teardown is the required cleanup path.
        let _ = self.commands.try_send(Command::Blur);
        let _ = unsafe { DestroyWindow(window) };
    }

    unsafe fn open_hover(&mut self) {
        if self.hover_open || self.hover_blocked || self.closing || self.disconnected {
            return;
        }
        self.hover_open = true;
        self.hover_has_frame = false;
        self.hover_foreground = unsafe { GetForegroundWindow() };
        unsafe {
            self.send(self.owner, Command::Open);
        }
    }

    unsafe fn show_hover_frame(&mut self) -> anyhow::Result<()> {
        if !self.hover_open {
            return Ok(());
        }
        if self.current.surface.is_none() || self.current.bgra.is_empty() {
            if self.hover_has_frame {
                self.hover_blocked = true;
                unsafe {
                    self.blur(self.owner);
                }
            }
            return Ok(());
        }
        let Some(button) = self.anchor.as_ref().and_then(HoverAnchor::button_rect) else {
            unsafe {
                self.blur(self.owner);
            }
            return Ok(());
        };
        if let Some(popup) = &mut self.popup {
            // The lab source uses 96 DPI. Keep its physical pixel aspect ratio,
            // but size this local flyout consistently with the local taskbar.
            let scale = f64::from(self.anchor.as_ref().map_or(96, HoverAnchor::dpi).max(96)) / 96.0;
            self.popup_rect = Some(popup.show(&self.current, button, scale)?);
            self.hover_has_frame = true;
        }
        Ok(())
    }

    unsafe fn popup_point(&self, point: POINT) -> Option<(u64, i32, i32)> {
        let generation = self.current.surface.as_ref()?.generation;
        let rect = self.popup_rect?;
        let captured = self.captured_generation == Some(generation);
        let (x, y) = source_point(
            rect,
            self.current.width,
            self.current.height,
            point.x,
            point.y,
            captured,
        )?;
        Some((generation, x, y))
    }

    unsafe fn popup_release(&mut self, point: POINT) {
        if self.captured_generation.is_none() {
            return;
        }
        let mapped = unsafe { self.popup_point(point) };
        self.captured_generation = None;
        let _ = unsafe { ReleaseCapture() };
        if let Some((generation, x, y)) = mapped {
            unsafe {
                self.send(
                    self.owner,
                    Command::Button {
                        generation,
                        x,
                        y,
                        down: false,
                    },
                );
            }
        } else {
            unsafe {
                self.blur(self.owner);
            }
        }
    }

    unsafe fn hover_wake(&mut self, flags: usize, edge: LPARAM) -> anyhow::Result<()> {
        let Some(anchor) = &mut self.anchor else {
            return Ok(());
        };
        let old_button = anchor.button_rect();
        let button = anchor.update()?;
        if old_button != button && self.hover_open {
            unsafe {
                self.show_hover_frame()?;
            }
        }
        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point)?;
        }
        if flags & 3 != 0 {
            point = decode_mouse_point(edge);
        }
        let Some(button) = button else {
            if self.hover_open {
                unsafe {
                    self.blur(self.owner);
                }
            }
            return Ok(());
        };
        let in_popup = self.popup_rect.is_some_and(|r| contains(r, point))
            && self
                .popup
                .as_ref()
                .is_some_and(|popup| unsafe { WindowFromPoint(point) } == popup.hwnd());
        let in_region = hover_contains(button, self.popup_rect, point);
        if !in_region {
            self.hover_blocked = false;
        }
        if !self.hover_open {
            return Ok(());
        }
        // Cancel before forwarding any edge if another window has taken focus.
        if unsafe { GetForegroundWindow() } != self.hover_foreground {
            self.hover_blocked = in_region;
            unsafe {
                self.blur(self.owner);
            }
            return Ok(());
        }
        // Both edges come from one ordered observer. Combining a delayed HWND
        // DOWN with an earlier global UP would leave a phantom held button.
        if flags & LEFT_BUTTON_DOWN != 0
            && flags & OVER_POPUP != 0
            && in_popup
            && self.captured_generation.is_none()
            && let Some((generation, x, y)) = unsafe { self.popup_point(point) }
            && unsafe {
                self.send(
                    self.owner,
                    Command::Button {
                        generation,
                        x,
                        y,
                        down: true,
                    },
                )
            }
        {
            self.captured_generation = Some(generation);
            unsafe {
                SetCapture(self.popup.as_ref().unwrap().hwnd());
            }
        }
        // A background NOACTIVATE window cannot rely on SetCapture outside
        // its bounds. The observational mouse hook also delivers left-up.
        if flags & LEFT_BUTTON_UP != 0 {
            unsafe {
                self.popup_release(point);
            }
        }
        if flags & 1 != 0 && !in_popup {
            self.hover_blocked = in_region;
            unsafe {
                self.blur(self.owner);
            }
        } else if self.captured_generation.is_some() || in_popup {
            if flags == 0
                && let Some((generation, x, y)) = unsafe { self.popup_point(point) }
            {
                unsafe {
                    self.send(self.owner, Command::Move { generation, x, y });
                }
            }
        } else if !in_region {
            unsafe {
                self.blur(self.owner);
            }
        }
        Ok(())
    }

    fn image_rect(&self, client: RECT) -> Option<RECT> {
        let required = (self.current.width as usize)
            .checked_mul(self.current.height as usize)?
            .checked_mul(4)?;
        if self.current.surface.is_none()
            || self.current.width == 0
            || self.current.height == 0
            || self.current.width > i32::MAX as u32
            || self.current.height > i32::MAX as u32
            || self.current.bgra.len() != required
            || self.display_bgra.len() != required
        {
            return None;
        }
        let available_width = (client.right - 32).max(0);
        let available_height = (client.bottom - 96).max(0);
        let scale = (available_width as f64 / self.current.width as f64)
            .min(available_height as f64 / self.current.height as f64)
            .min(1.0);
        let width = (self.current.width as f64 * scale).floor() as i32;
        let height = (self.current.height as f64 * scale).floor() as i32;
        if width == 0 || height == 0 {
            return None;
        }
        let left = 16 + (available_width - width) / 2;
        let top = 80 + (available_height - height) / 2;
        Some(RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        })
    }

    unsafe fn paint(&self, window: HWND) {
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(window, &mut paint);
            let mut client = RECT::default();
            let _ = GetClientRect(window, &mut client);
            FillRect(dc, &client, HBRUSH(GetStockObject(DKGRAY_BRUSH).0));
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00f0f0f0));
            let font = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
            let status = if self.disconnected {
                "Disconnected — close this window and reconnect.".to_owned()
            } else {
                format!(
                    "{}  |  frame {}  |  Escape closes preview",
                    self.current.message, self.current.sequence
                )
            };
            let mut text: Vec<_> = status.encode_utf16().collect();
            let mut text_rect = RECT {
                left: 16,
                top: 52,
                right: client.right - 16,
                bottom: 76,
            };
            DrawTextW(
                dc,
                &mut text,
                &mut text_rect,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            if let Some(rect) = self.image_rect(client) {
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: self.current.width as i32,
                        biHeight: -(self.current.height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                SetStretchBltMode(dc, COLORONCOLOR);
                StretchDIBits(
                    dc,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    0,
                    0,
                    self.current.width as i32,
                    self.current.height as i32,
                    Some(self.display_bgra.as_ptr().cast()),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            } else {
                let mut text: Vec<_> =
                    "Hover this application's taskbar icon to show the remote preview."
                        .encode_utf16()
                        .collect();
                let mut rect = RECT {
                    left: 24,
                    top: 108,
                    right: client.right - 24,
                    bottom: client.bottom - 24,
                };
                DrawTextW(dc, &mut text, &mut rect, DT_LEFT | DT_WORDBREAK);
            }
            SelectObject(dc, font);
            let _ = EndPaint(window, &paint);
        }
    }
}

unsafe extern "system" fn popup_proc(
    window: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            return DefWindowProcW(window, message, wp, lp);
        }
        if message == WM_MOUSEACTIVATE {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        let pointer = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut RefCell<State>;
        if pointer.is_null() {
            return DefWindowProcW(window, message, wp, lp);
        }
        let Ok(mut state) = (&*pointer).try_borrow_mut() else {
            return DefWindowProcW(window, message, wp, lp);
        };
        let owner = state.owner;
        match message {
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP => LRESULT(0),
            WM_CAPTURECHANGED if state.captured_generation.take().is_some() => {
                state.blur(owner);
                LRESULT(0)
            }
            WM_CLOSE => {
                state.blur(owner);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            _ => DefWindowProcW(window, message, wp, lp),
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        if message == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            return DefWindowProcW(window, message, wp, lp);
        }
        if message == WM_DPICHANGED {
            let rect = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(
                window,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
            let _ = PostMessageW(Some(window), HOVER_WAKE, WPARAM(0), LPARAM(0));
            return LRESULT(0);
        }
        let pointer = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut RefCell<State>;
        if pointer.is_null() {
            return DefWindowProcW(window, message, wp, lp);
        }
        // SetFocus/ReleaseCapture/DestroyWindow can synchronously reenter this procedure.
        // State transitions clear capture before those calls; incidental reentrant messages
        // use normal Win32 handling instead of creating aliased mutable Rust references.
        let cell = &*pointer;
        let Ok(mut state) = cell.try_borrow_mut() else {
            return DefWindowProcW(window, message, wp, lp);
        };
        match message {
            HOVER_OPEN => {
                let mut point = POINT::default();
                if GetCursorPos(&mut point).is_ok()
                    && state
                        .anchor
                        .as_ref()
                        .and_then(HoverAnchor::button_rect)
                        .is_some_and(|r| contains(r, point))
                {
                    state.open_hover();
                }
                LRESULT(0)
            }
            HOVER_WAKE => {
                if let Err(error) = state.hover_wake(wp.0, lp) {
                    eprintln!("Taskbar hover mapping: {error:#}");
                    state.blur(window);
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                state.blur(window);
                if let Some(anchor) = &mut state.anchor {
                    anchor.invalidate();
                }
                let _ = PostMessageW(Some(window), HOVER_WAKE, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            FRAME_READY => {
                state.notification_pending.store(false, Ordering::Release);
                let current = state.updates.borrow_and_update().clone();
                if state.captured_generation.is_some()
                    && state.captured_generation != current.surface.as_ref().map(|s| s.generation)
                {
                    state.captured_generation = None;
                    let _ = ReleaseCapture();
                }
                state.apply_update(current);
                if let Err(error) = state.show_hover_frame() {
                    state.error = Some(format!("Cannot present taskbar video: {error:#}"));
                    state.close(window);
                }
                let _ = InvalidateRect(Some(window), None, false);
                LRESULT(0)
            }
            DISCONNECTED => {
                state.blur(window);
                state.disconnected = true;
                state.captured_generation = None;
                let _ = ReleaseCapture();
                state.apply_update(Arc::new(Update::status("Disconnected")));
                let _ = InvalidateRect(Some(window), None, false);
                LRESULT(0)
            }
            WM_PAINT => {
                state.paint(window);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                let _ = InvalidateRect(Some(window), None, false);
                LRESULT(0)
            }
            WM_ACTIVATE if wp.0 & 0xffff == WA_INACTIVE as usize => {
                state.blur(window);
                LRESULT(0)
            }
            WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => {
                state.blur(window);
                LRESULT(0)
            }
            WM_CLOSE => {
                state.close(window);
                LRESULT(0)
            }
            _ => DefWindowProcW(window, message, wp, lp),
        }
    }
}

/// Runs a native test window on the calling thread; the caller must have a Tokio runtime.
/// The endpoint owner must close the connection when this function returns.
pub fn run(
    commands: mpsc::Sender<Command>,
    updates: watch::Receiver<Arc<Update>>,
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Handle::try_current().context("client needs a Tokio runtime")?;
    let previous_dpi =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    anyhow::ensure!(
        !previous_dpi.0.is_null(),
        "set client per-monitor DPI awareness"
    );
    let _dpi = DpiScope(previous_dpi);
    let app_id = format!("AnyRemote.Lab.ShellPreview.{}", std::process::id());
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(&app_id))?;
    }
    let pending = Arc::new(AtomicBool::new(false));
    let current = updates.borrow().clone();
    let background_bgr = background_bgr()?;
    let display_bgra = composite_premultiplied(&current.bgra, background_bgr);
    let mut state = Box::new(RefCell::new(State {
        current,
        display_bgra,
        background_bgr,
        updates: updates.clone(),
        commands,
        notification_pending: pending.clone(),
        captured_generation: None,
        disconnected: false,
        closing: false,
        error: None,
        owner: HWND::default(),
        anchor: None,
        popup: None,
        popup_rect: None,
        hover_open: false,
        hover_has_frame: false,
        hover_blocked: false,
        hover_foreground: HWND::default(),
    }));
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AnyRemoteShellPixelPreview"),
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        anyhow::ensure!(RegisterClassW(&class) != 0, "register client window class");
        let _registered = RegisteredClass(instance.into());
        let window = CreateWindowExW(
            WS_EX_APPWINDOW,
            class.lpszClassName,
            w!("AnyRemote - Taskbar Video Preview"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1080,
            680,
            None,
            None,
            Some(instance.into()),
            Some((&mut *state as *mut RefCell<State>).cast()),
        )?;
        let _window = OwnedWindow(window);
        state.borrow_mut().owner = window;
        let popup = PreviewPopup::new(
            window,
            (&mut *state as *mut RefCell<State>).cast(),
            Some(popup_proc),
        )?;
        let popup_window = popup.hwnd();
        state.borrow_mut().popup = Some(popup);
        state.borrow_mut().anchor = Some(HoverAnchor::new(window, &app_id, popup_window)?);
        let instruction = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("Hover the taskbar icon to use the remote preview."),
            WS_CHILD | WS_VISIBLE,
            16,
            12,
            1000,
            32,
            Some(window),
            None,
            Some(instance.into()),
            None,
        )?;
        SendMessageW(
            instruction,
            WM_SETFONT,
            Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)),
            Some(LPARAM(1)),
        );
        let window_id = window.0 as usize;
        let (cancel, mut cancelled) = oneshot::channel::<()>();
        let task = runtime.spawn(async move {
            let mut updates = updates;
            loop {
                tokio::select! {
                    _ = &mut cancelled => break,
                    result = updates.changed() => {
                        if result.is_err() {
                            let _ = PostMessageW(Some(HWND(window_id as *mut _)), DISCONNECTED, WPARAM(0), LPARAM(0));
                            break;
                        }
                        if !pending.swap(true, Ordering::AcqRel)
                            && PostMessageW(Some(HWND(window_id as *mut _)), FRAME_READY, WPARAM(0), LPARAM(0)).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        let _updates = UpdateTask {
            cancel: Some(cancel),
            task,
        };
        let _ = ShowWindow(window, SW_SHOWMINNOACTIVE);
        let _ = PostMessageW(Some(window), HOVER_WAKE, WPARAM(0), LPARAM(0));
        let mut message = MSG::default();
        loop {
            let result = GetMessageW(&mut message, None, 0, 0);
            if result.0 <= 0 {
                if result.0 < 0 {
                    state.borrow_mut().error = Some("GetMessageW failed".into());
                    state.borrow_mut().close(window);
                }
                break;
            }
            // Escape applies while the diagnostic window owns keyboard focus.
            if message.message == WM_KEYDOWN && message.wParam.0 == VK_ESCAPE.0 as usize {
                state.borrow_mut().blur(window);
                continue;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    if let Some(error) = state.borrow_mut().error.take() {
        anyhow::bail!(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_and_opaque_pixels_use_the_correct_background_and_channels() {
        let source = [0, 0, 0, 0, 20, 90, 210, 255];
        let display = composite_premultiplied(&source, [12, 34, 56]);
        assert_eq!(display, [12, 34, 56, 255, 20, 90, 210, 255]);
        assert_eq!(source, [0, 0, 0, 0, 20, 90, 210, 255]);
    }

    #[test]
    fn shadow_and_premultiplied_color_are_composited_once() {
        // A black 50% shadow darkens the 64-gray client background to 32.
        // A 50% red source already stores red=128, so it must not be halved again.
        let source = [0, 0, 0, 128, 0, 0, 128, 128, 0, 0, 0, 3];
        assert_eq!(
            composite_premultiplied(&source, [64; 3]),
            [32, 32, 32, 255, 32, 32, 160, 255, 63, 63, 63, 255]
        );
    }

    #[test]
    fn letterbox_is_not_remote_content() {
        let image = RECT {
            left: 100,
            top: 80,
            right: 500,
            bottom: 280,
        };
        assert_eq!(source_point(image, 800, 400, 99, 100, false), None);
        assert_eq!(source_point(image, 800, 400, 500, 100, false), None);
        assert_eq!(
            source_point(image, 800, 400, 300, 180, false),
            Some((400, 200))
        );
        assert_eq!(
            source_point(image, 800, 400, 499, 279, false),
            Some((798, 398))
        );
    }

    #[test]
    fn captured_release_preserves_outside_signed_coordinates() {
        let image = RECT {
            left: 100,
            top: 80,
            right: 500,
            bottom: 280,
        };
        assert_eq!(
            source_point(image, 800, 400, -20, -10, true),
            Some((-240, -180))
        );
        assert_eq!(
            source_point(image, 800, 400, 550, 310, true),
            Some((900, 460))
        );
    }
}
