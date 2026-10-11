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
            Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, VK_ESCAPE},
            Shell::SetCurrentProcessExplicitAppUserModelID,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, w},
};

use crate::hover_region::hover_contains;
use crate::preview_popup::PreviewPopup;
use crate::taskbar_hover::{
    HOVER_OPEN, HOVER_WAKE, HoverAnchor, LEFT_BUTTON_DOWN, LEFT_BUTTON_UP, OVER_POPUP,
    decode_mouse_edge, decode_mouse_point,
};
use crate::{AppView, Command, Update, WindowInfo};

mod attachment;
pub use attachment::{Attachment, Boundary, Callbacks};

const FRAME_READY: u32 = WM_APP + 0x5a0;
const DISCONNECTED: u32 = WM_APP + 0x5a1;
const FOCUS_CHECK: u32 = WM_APP + 0x5a2;

fn focus_log_timestamp_us() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
}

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
    attached: Option<attachment::Attached>,
    app: Option<AppView>,
    app_display: Vec<u8>,
    app_capture: Option<u64>,
    local_active: bool,
    focus_request: u64,
    focus_initialized: bool,
    remote_focus_revision: Option<u64>,
    remote_focus_ack: u64,
    last_external: HWND,
    configured_dpi: u32,
    fitted_dpi: u32,
    fitted_size: [u32; 2],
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
    popup_epoch: usize,
    hover_open: bool,
    hover_has_frame: bool,
    hover_blocked: bool,
    hover_foreground: HWND,
}

/// Consume only the revision caused by our settled intent. A latest snapshot
/// may also contain a subsequent native change, which must still be mirrored.
fn take_remote_focus_change(
    popup_pressed: bool,
    info: &WindowInfo,
    requested: u64,
    acknowledged: &mut u64,
    observed_revision: &mut Option<u64>,
) -> bool {
    // Shell may activate its APP on pointer-down. Applying that activation to
    // this owner before pointer-up would dismiss our nonactivating flyout and
    // cancel the source gesture. An invisible source proxy may also briefly
    // receive focus before its visible APP. Neither case settles the visible
    // focus destination, so do not consume its acknowledgement or revision.
    if popup_pressed || info.focus_transition {
        return false;
    }
    if info.focus_ack < *acknowledged {
        return false;
    }
    *acknowledged = info.focus_ack;
    *observed_revision = Some(observed_revision.unwrap_or(0).max(info.focus_ack_revision));
    if info.focus_ack < requested || info.focus_revision <= observed_revision.unwrap_or(0) {
        return false;
    }
    *observed_revision = Some(info.focus_revision);
    true
}

fn contains(rect: RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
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
    fn is_family(&self, hwnd: HWND) -> bool {
        hwnd == self.owner
            || self
                .attached
                .as_ref()
                .is_some_and(|a| (a.callbacks.is_family)(hwnd))
    }

    unsafe fn configure(&mut self) {
        if self.attached.is_some() {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(self.owner) }.max(96);
        if dpi != self.configured_dpi {
            self.configured_dpi = dpi;
            unsafe {
                self.send(self.owner, Command::Configure { dpi });
            }
        }
    }

    unsafe fn check_focus(&mut self) {
        let foreground = unsafe { GetForegroundWindow() };
        if self.hover_open && foreground != self.hover_foreground {
            self.hover_blocked = true;
            unsafe { self.cancel_hover_for_foreground(foreground) };
        }
        let active = self.is_family(foreground);
        if !active
            && !foreground.is_invalid()
            && unsafe { GetAncestor(foreground, GA_ROOTOWNER) } != self.owner
        {
            self.last_external = foreground;
        }
        if self.local_active != active {
            eprintln!(
                "client_preview_local_focus timestamp_us={} active={active} foreground={} captured={:?} hover_open={}",
                focus_log_timestamp_us(),
                foreground.0 as usize,
                self.captured_generation,
                self.hover_open
            );
            self.local_active = active;
            if !self.focus_initialized {
                return;
            }
            self.focus_request += 1;
            if !active {
                self.app_capture = None;
                if self.attached.is_none() {
                    let _ = unsafe { ReleaseCapture() };
                }
                unsafe {
                    self.blur(self.owner);
                }
            }
            unsafe {
                self.send(
                    self.owner,
                    Command::WindowFocus {
                        active,
                        request: self.focus_request,
                    },
                );
            }
        }
    }

    unsafe fn apply_app(&mut self, app: Option<AppView>) {
        let Some(app) = app else { return };
        if !self.focus_initialized {
            self.focus_initialized = true;
            self.focus_request = app.info.focus_ack.saturating_add(1);
            self.local_active = self.is_family(unsafe { GetForegroundWindow() });
            let command = Command::WindowFocus {
                active: self.local_active,
                request: self.focus_request,
            };
            unsafe {
                if self.attached.is_some() {
                    self.queue_initial_focus(command);
                } else {
                    self.send(self.owner, command);
                }
            }
        }
        if self.attached.is_some() {
            // The existing APP client owns its image, title, sizing and DPI.
            unsafe { self.apply_remote_focus(&app.info) };
            self.app = Some(app);
            return;
        }
        if app.width > 0
            && app.height > 0
            && app.info.dpi == self.configured_dpi
            && (self.fitted_dpi != app.info.dpi || self.fitted_size != [app.width, app.height])
        {
            self.fitted_dpi = app.info.dpi;
            self.fitted_size = [app.width, app.height];
            // Initially present actual source pixels at 1:1. A smaller desktop
            // can still fit the complete APP, and later user resizing is kept.
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if unsafe {
                GetMonitorInfoW(
                    MonitorFromWindow(self.owner, MONITOR_DEFAULTTONEAREST),
                    &mut monitor,
                )
                .as_bool()
            } && unsafe { GetWindowPlacement(self.owner, &mut placement).is_ok() }
            {
                let mut desired = RECT {
                    left: 0,
                    top: 0,
                    right: app.width as i32 + 16,
                    bottom: app.height as i32 + 80,
                };
                let _ = unsafe {
                    AdjustWindowRectExForDpi(
                        &mut desired,
                        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                        false,
                        WS_EX_APPWINDOW,
                        app.info.dpi,
                    )
                };
                let width =
                    (desired.right - desired.left).min(monitor.rcWork.right - monitor.rcWork.left);
                let height =
                    (desired.bottom - desired.top).min(monitor.rcWork.bottom - monitor.rcWork.top);
                let old = placement.rcNormalPosition;
                // WINDOWPLACEMENT uses workspace coordinates for ordinary windows.
                let work_left = monitor.rcWork.left - monitor.rcMonitor.left;
                let work_top = monitor.rcWork.top - monitor.rcMonitor.top;
                let left = old.left.clamp(
                    monitor.rcWork.left - work_left,
                    monitor.rcWork.right - work_left - width,
                );
                let top = old.top.clamp(
                    monitor.rcWork.top - work_top,
                    monitor.rcWork.bottom - work_top - height,
                );
                placement.rcNormalPosition = RECT {
                    left,
                    top,
                    right: left + width,
                    bottom: top + height,
                };
                let _ = unsafe { SetWindowPlacement(self.owner, &placement) };
            }
        }
        if self.app.as_ref().is_none_or(|old| {
            old.capture_timestamp_100ns != app.capture_timestamp_100ns
                || old.width != app.width
                || old.height != app.height
                || old.info.generation != app.info.generation
        }) {
            if self.app.as_ref().is_some_and(|old| {
                old.width != app.width || old.height != app.height || old.info.dpi != app.info.dpi
            }) {
                self.app_capture = None;
                let _ = unsafe { ReleaseCapture() };
            }
            self.app_display = composite_premultiplied(&app.bgra, self.background_bgr);
        }
        if self
            .app
            .as_ref()
            .is_none_or(|old| old.info.title != app.info.title)
        {
            let title = HSTRING::from(format!("AnyRemote — {}", app.info.title));
            let _ = unsafe { SetWindowTextW(self.owner, &title) };
        }
        unsafe { self.apply_remote_focus(&app.info) };
        self.app = Some(app);
    }

    unsafe fn apply_remote_focus(&mut self, info: &WindowInfo) {
        // Delayed remote state cannot undo a newer local focus request.
        if take_remote_focus_change(
            self.captured_generation.is_some(),
            info,
            self.focus_request,
            &mut self.remote_focus_ack,
            &mut self.remote_focus_revision,
        ) {
            let foreground = unsafe { GetForegroundWindow() };
            eprintln!(
                "client_preview_remote_focus timestamp_us={} active={} revision={} ack={} foreground={} captured={:?} hover_open={}",
                focus_log_timestamp_us(),
                info.active,
                info.focus_revision,
                info.focus_ack,
                foreground.0 as usize,
                self.captured_generation,
                self.hover_open
            );
            if info.active && !self.is_family(foreground) {
                if !foreground.is_invalid() {
                    self.last_external = foreground;
                }
                if unsafe { IsIconic(self.owner).as_bool() } {
                    let _ = unsafe { ShowWindow(self.owner, SW_RESTORE) };
                }
                if !unsafe { SetForegroundWindow(self.owner).as_bool() } {
                    self.error = Some("Windows denied a remote activation request".into());
                }
            } else if !info.active
                && self.is_family(foreground)
                && unsafe { IsWindow(Some(self.last_external)).as_bool() }
            {
                let _ = unsafe { SetForegroundWindow(self.last_external) };
            }
            // Suppress the matching WM_ACTIVATE echo, while a later user switch
            // remains a new intent and receives a new request number.
            self.local_active = self.is_family(unsafe { GetForegroundWindow() });
        }
    }

    fn app_rect(&self, client: RECT) -> Option<RECT> {
        let app = self.app.as_ref()?;
        if app.width == 0
            || app.height == 0
            || self.app_display.len() != app.width as usize * app.height as usize * 4
        {
            return None;
        }
        let scale = (f64::from((client.right - 16).max(1)) / f64::from(app.width))
            .min(f64::from((client.bottom - 80).max(1)) / f64::from(app.height));
        let width = (f64::from(app.width) * scale) as i32;
        let height = (f64::from(app.height) * scale) as i32;
        if width == 0 || height == 0 {
            return None;
        }
        let left = (client.right - width) / 2;
        Some(RECT {
            left,
            right: left + width,
            top: 72,
            bottom: 72 + height,
        })
    }

    unsafe fn app_pointer(&self, position: LPARAM) -> Option<(u64, i32, i32)> {
        let app = self.app.as_ref()?;
        let mut bounds = RECT::default();
        unsafe { GetClientRect(self.owner, &mut bounds).ok()? };
        let image = self.app_rect(bounds)?;
        let (x, y) = source_point(
            image,
            app.width,
            app.height,
            position.0 as u16 as i16 as i32,
            (position.0 >> 16) as u16 as i16 as i32,
            self.app_capture.is_some(),
        )?;
        Some((self.app_capture.unwrap_or(app.info.generation), x, y))
    }
    fn apply_update(&mut self, update: Arc<Update>) {
        if self.attached.is_none()
            && (self.current.capture_timestamp_100ns != update.capture_timestamp_100ns
                || self.current.width != update.width
                || self.current.height != update.height
                || self.current.surface != update.surface)
        {
            // Cache only the local presentation. Keep received BGRA and alpha unchanged.
            self.display_bgra = composite_premultiplied(&update.bgra, self.background_bgr);
        }
        self.current = update;
    }

    unsafe fn apply_unavailable(&mut self, update: Arc<Update>) {
        self.publish_popup(None);
        self.app = None;
        self.app_display.clear();
        self.app_capture = None;
        self.captured_generation = None;
        self.hover_open = false;
        self.hover_has_frame = false;
        self.popup_rect = None;
        self.error = None;
        // Clear ownership before ReleaseCapture/ShowWindow can reenter WndProc.
        let _ = unsafe { ReleaseCapture() };
        if let Some(popup) = &mut self.popup {
            popup.hide();
        }
        if let Some(anchor) = &mut self.anchor {
            anchor.suppress(true);
        }
        self.apply_update(update);
    }

    unsafe fn send(&mut self, window: HWND, command: Command) -> bool {
        if self.closing || self.disconnected || self.current.unavailable.is_some() {
            return false;
        }
        if self.attached.is_some() {
            if matches!(command, Command::Open | Command::WindowFocus { .. }) {
                return unsafe { self.queue_boundary(command) };
            }
            if matches!(command, Command::Blur) {
                let attached = self.attached.as_mut().unwrap();
                attached
                    .pending
                    .retain(|(_, command)| !matches!(command, Command::Open));
                attached.release_requested = true;
                attached.release_ack = None;
                attached.preview_ready = false;
                attached.open_ack = None;
            }
        }
        unsafe { self.send_direct(window, command) }
    }

    unsafe fn send_direct(&mut self, window: HWND, command: Command) -> bool {
        if matches!(command, Command::Button { .. }) {
            eprintln!("client_preview_submit {command:?}");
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
        if self.hover_open || self.captured_generation.is_some() {
            eprintln!(
                "client_preview_cancel open={} captured={:?} foreground={} hover_foreground={}",
                self.hover_open,
                self.captured_generation,
                unsafe { GetForegroundWindow() }.0 as usize,
                self.hover_foreground.0 as usize
            );
        }
        self.publish_popup(None);
        self.hover_open = false;
        self.hover_has_frame = false;
        self.popup_rect = None;
        if let Some(popup) = &mut self.popup {
            popup.hide();
        }
        if self.captured_generation.take().is_some() {
            unsafe { self.release_popup_capture() };
        }
        unsafe { self.send(window, Command::Blur) };
    }

    unsafe fn close(&mut self, window: HWND) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.publish_popup(None);
        if let Some(popup) = &mut self.popup {
            popup.hide();
        }
        if let Some(anchor) = &mut self.anchor {
            anchor.suppress(true);
        }
        self.anchor.take();
        let owned_capture = self.captured_generation.take().is_some();
        self.app_capture = None;
        if self.attached.is_none() {
            let _ = unsafe { ReleaseCapture() };
        } else if owned_capture {
            unsafe { self.release_popup_capture() };
        }
        // If this fails, endpoint teardown is the required cleanup path.
        let _ = self.commands.try_send(Command::Blur);
        if let Some(attached) = &mut self.attached {
            (attached.callbacks.stopped)(self.error.as_deref().unwrap_or("Shell preview stopped"));
        } else {
            let _ = unsafe { DestroyWindow(window) };
        }
    }

    unsafe fn open_hover(&mut self) {
        if self.hover_open
            || self.hover_blocked
            || self.closing
            || self.disconnected
            || self.current.unavailable.is_some()
        {
            return;
        }
        self.hover_open = true;
        self.hover_has_frame = false;
        self.hover_foreground = unsafe { GetForegroundWindow() };
        eprintln!(
            "client_preview_open foreground={} owner={} local_active={} remote_active={:?} source_dpi={} local_dpi={}",
            self.hover_foreground.0 as usize,
            self.owner.0 as usize,
            self.local_active,
            self.app.as_ref().map(|app| app.info.active),
            self.current.source_dpi,
            self.anchor.as_ref().map_or(96, HoverAnchor::dpi)
        );
        unsafe {
            self.send(self.owner, Command::Open);
        }
    }

    unsafe fn show_hover_frame(&mut self) -> anyhow::Result<()> {
        if !self.hover_open || self.attached.as_ref().is_some_and(|a| !a.preview_ready) {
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
            // The frame is in source physical pixels. Convert its source DPI
            // to this taskbar's DPI exactly once.
            let scale = f64::from(self.anchor.as_ref().map_or(96, HoverAnchor::dpi).max(96))
                / f64::from(self.current.source_dpi.max(96));
            let rect = popup.show(&self.current, button, scale)?;
            let generation = self.current.surface.as_ref().unwrap().generation;
            let previous_epoch = self.popup_epoch;
            self.popup_rect = Some(rect);
            self.publish_popup(Some((rect, generation)));
            if previous_epoch != self.popup_epoch && self.captured_generation.is_some() {
                // A held gesture cannot change geometry/lifetime. Release it
                // explicitly rather than waiting for an UP with a stale epoch.
                unsafe { self.blur(self.owner) };
                return Ok(());
            }
            self.hover_has_frame = true;
        }
        Ok(())
    }

    fn publish_popup(&mut self, geometry: Option<(RECT, u64)>) {
        self.popup_epoch = self
            .anchor
            .as_mut()
            .map_or(0, |anchor| anchor.publish_popup(geometry));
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
        if !captured
            && self
                .current
                .bgra
                .get((y as usize * self.current.width as usize + x as usize) * 4 + 3)
                .copied()
                .unwrap_or(0)
                == 0
        {
            return None;
        }
        Some((generation, x, y))
    }

    unsafe fn popup_release(&mut self, point: POINT) {
        if self.captured_generation.is_none() {
            return;
        }
        let mapped = unsafe { self.popup_point(point) };
        self.captured_generation = None;
        unsafe { self.release_popup_capture() };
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
            // Queue source UP first. Any resulting local foreground change can
            // then dismiss the flyout without turning that click into a cancel.
            if let Some(info) = self.app.as_ref().map(|app| app.info.clone()) {
                unsafe { self.apply_remote_focus(&info) };
            }
        } else {
            unsafe {
                self.blur(self.owner);
            }
        }
    }

    unsafe fn release_popup_capture(&self) {
        if self
            .popup
            .as_ref()
            .is_some_and(|popup| unsafe { GetCapture() } == popup.hwnd())
        {
            let _ = unsafe { ReleaseCapture() };
        }
    }

    unsafe fn cancel_hover_for_foreground(&mut self, foreground: HWND) {
        unsafe { self.blur(self.owner) };
        if !self.is_family(foreground)
            && unsafe { GetAncestor(foreground, GA_ROOTOWNER) } != self.owner
            && self.focus_initialized
        {
            // The owner may have been inactive throughout this popup. Still
            // supersede the held click's deferred remote activation when the
            // user chooses a different local foreground window. FRAME_READY
            // and hook notifications can arrive in either order.
            self.focus_request += 1;
            self.local_active = false;
            unsafe {
                self.send(
                    self.owner,
                    Command::WindowFocus {
                        active: false,
                        request: self.focus_request,
                    },
                );
            }
        }
    }

    unsafe fn hover_wake(&mut self, word: usize, edge: LPARAM) -> anyhow::Result<()> {
        let (flags, edge_epoch) = decode_mouse_edge(word);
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
        if flags & 3 != 0 && (self.hover_open || flags & OVER_POPUP != 0) {
            let hit = unsafe { WindowFromPoint(point) };
            eprintln!(
                "client_preview_edge flags={flags} epoch={edge_epoch}/{} point={},{} hit={} popup={} rect={:?} button={button:?} open={} blocked={} captured={:?} foreground={} hover_foreground={} source={}x{} source_dpi={} local_dpi={}",
                self.popup_epoch,
                point.x,
                point.y,
                hit.0 as usize,
                self.popup
                    .as_ref()
                    .map_or(0, |popup| popup.hwnd().0 as usize),
                self.popup_rect,
                self.hover_open,
                self.hover_blocked,
                self.captured_generation,
                unsafe { GetForegroundWindow() }.0 as usize,
                self.hover_foreground.0 as usize,
                self.current.width,
                self.current.height,
                self.current.source_dpi,
                self.anchor.as_ref().map_or(96, HoverAnchor::dpi),
            );
        }
        if flags & 3 != 0 && edge_epoch != self.popup_epoch {
            if flags & LEFT_BUTTON_UP != 0 && self.captured_generation.is_some() {
                unsafe { self.blur(self.owner) };
            }
            return Ok(());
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
        let foreground = unsafe { GetForegroundWindow() };
        if foreground != self.hover_foreground {
            self.hover_blocked = in_region;
            unsafe {
                self.cancel_hover_for_foreground(foreground);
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
        if self.current.unavailable.is_some()
            || self.current.surface.is_none()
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
            let status = if self.current.unavailable.is_some() {
                "Remote session unavailable".to_owned()
            } else if self.disconnected {
                "Disconnected — close this window and reconnect.".to_owned()
            } else if let Some(app) = &self.app {
                format!(
                    "Local / APP / Shell DPI: {} / {} / {} | Remote focus: {} | {}",
                    self.configured_dpi,
                    app.info.dpi,
                    self.current.source_dpi,
                    app.info.active,
                    self.error
                        .as_deref()
                        .or(app.info.dpi_error.as_deref())
                        .unwrap_or(&self.current.message)
                )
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
            let image = self
                .app
                .as_ref()
                .and_then(|app| {
                    self.app_rect(client)
                        .map(|rect| (rect, app.width, app.height, &self.app_display))
                })
                .or_else(|| {
                    self.image_rect(client).map(|rect| {
                        (
                            rect,
                            self.current.width,
                            self.current.height,
                            &self.display_bgra,
                        )
                    })
                });
            if let Some((rect, width, height, pixels)) = image {
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width as i32,
                        biHeight: -(height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                SetStretchBltMode(dc, HALFTONE);
                let _ = SetBrushOrgEx(dc, 0, 0, None);
                StretchDIBits(
                    dc,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    0,
                    0,
                    width as i32,
                    height as i32,
                    Some(pixels.as_ptr().cast()),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            } else {
                let mut text: Vec<_> = self
                    .current
                    .unavailable
                    .as_deref()
                    .unwrap_or("Hover this application's taskbar icon to show the remote preview.")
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
            WM_MOUSEMOVE => LRESULT(0),
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                eprintln!(
                    "client_preview_native message={message} point={},{} captured={:?}",
                    lp.0 as u16 as i16,
                    (lp.0 >> 16) as u16 as i16,
                    state.captured_generation,
                );
                LRESULT(0)
            }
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
        // Record even synchronous activation while State is already borrowed.
        // These native events distinguish Host focus changes from remote pixels.
        if message == WM_ACTIVATE {
            eprintln!(
                "client_native_activate timestamp_us={} window={} state={} other={} foreground={}",
                focus_log_timestamp_us(),
                window.0 as usize,
                wp.0 & 0xffff,
                lp.0 as usize,
                GetForegroundWindow().0 as usize
            );
        }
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
            let _ = PostMessageW(Some(window), FOCUS_CHECK, WPARAM(0), LPARAM(0));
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
                let _ = PostMessageW(Some(window), FOCUS_CHECK, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            FRAME_READY => {
                state.notification_pending.store(false, Ordering::Release);
                let current = state.updates.borrow_and_update().clone();
                if current.unavailable.is_some() {
                    state.apply_unavailable(current);
                    let _ = InvalidateRect(Some(window), None, false);
                    return LRESULT(0);
                }
                if state.current.unavailable.is_some() {
                    return LRESULT(0);
                }
                if state.focus_initialized {
                    state.check_focus();
                }
                state.apply_app(current.app.clone());
                let popup_gesture_ended = state.captured_generation.is_some()
                    && state.captured_generation != current.surface.as_ref().map(|s| s.generation);
                if popup_gesture_ended {
                    // A new geometry or closed panel invalidates the held source
                    // coordinates. Release source ownership before applying any
                    // native activation that arrived in this same last snapshot.
                    state.blur(window);
                }
                state.apply_update(current);
                if let Err(error) = state.show_hover_frame() {
                    state.error = Some(format!("Cannot present taskbar video: {error:#}"));
                    state.close(window);
                }
                if popup_gesture_ended
                    && let Some(info) = state.app.as_ref().map(|app| app.info.clone())
                {
                    state.apply_remote_focus(&info);
                }
                let _ = InvalidateRect(Some(window), None, false);
                LRESULT(0)
            }
            DISCONNECTED => {
                state.blur(window);
                state.disconnected = true;
                state.captured_generation = None;
                let _ = ReleaseCapture();
                if state.current.unavailable.is_none() {
                    state.apply_update(Arc::new(Update::status("Disconnected")));
                }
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
            FOCUS_CHECK => {
                state.configure();
                state.check_focus();
                LRESULT(0)
            }
            WM_ACTIVATE => {
                let _ = PostMessageW(Some(window), FOCUS_CHECK, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if let Some((generation, x, y)) = state.app_pointer(lp) {
                    state.send(
                        window,
                        Command::WindowPointer {
                            generation,
                            x,
                            y,
                            down: None,
                        },
                    );
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                state.check_focus();
                if let Some((generation, x, y)) = state.app_pointer(lp)
                    && state.send(
                        window,
                        Command::WindowPointer {
                            generation,
                            x,
                            y,
                            down: Some(true),
                        },
                    )
                {
                    state.app_capture = Some(generation);
                    SetCapture(window);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if let Some((generation, x, y)) = state.app_pointer(lp)
                    && state.app_capture.is_some()
                {
                    state.app_capture = None;
                    let _ = ReleaseCapture();
                    state.send(
                        window,
                        Command::WindowPointer {
                            generation,
                            x,
                            y,
                            down: Some(false),
                        },
                    );
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED if state.app_capture.take().is_some() => {
                state.focus_request += 1;
                let request = state.focus_request;
                let active = state.local_active;
                state.send(window, Command::WindowFocus { active, request });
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
        attached: None,
        app: None,
        app_display: Vec::new(),
        app_capture: None,
        local_active: false,
        focus_request: 1,
        focus_initialized: false,
        remote_focus_revision: None,
        remote_focus_ack: 0,
        last_external: unsafe { GetForegroundWindow() },
        configured_dpi: 0,
        fitted_dpi: 0,
        fitted_size: [0; 2],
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
        popup_epoch: 0,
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
        state.borrow_mut().configure();
        let _ = PostMessageW(Some(window), FRAME_READY, WPARAM(0), LPARAM(0));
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
    fn internal_focus_transition_defers_ack_until_visible_activation() {
        let mut info = WindowInfo {
            active: false,
            focus_transition: true,
            focus_ack: 5,
            focus_ack_revision: 11,
            focus_revision: 12,
            ..Default::default()
        };
        let mut acknowledged = 4;
        let mut revision = Some(10);
        assert!(!take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (4, Some(10)));

        info.active = true;
        info.focus_transition = false;
        info.focus_revision = 13;
        assert!(take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (5, Some(13)));
        assert!(!take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
    }

    #[test]
    fn internal_focus_transition_settles_external_blur_at_same_revision() {
        let mut info = WindowInfo {
            active: false,
            focus_transition: true,
            focus_ack: 5,
            focus_ack_revision: 11,
            focus_revision: 12,
            ..Default::default()
        };
        let mut acknowledged = 5;
        let mut revision = Some(11);
        assert!(!take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (5, Some(11)));

        // The visible external window is also outside our APP family. No raw
        // active change occurs, but its settled inactive state must be applied.
        info.focus_transition = false;
        assert!(take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (5, Some(12)));
        assert!(!take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
    }

    #[test]
    fn popup_press_defers_merged_ack_and_activation_until_release() {
        let info = WindowInfo {
            active: true,
            focus_ack: 5,
            focus_ack_revision: 11,
            focus_revision: 12,
            ..Default::default()
        };
        let mut acknowledged = 4;
        let mut revision = Some(10);
        assert!(!take_remote_focus_change(
            true,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (4, Some(10)));
        assert!(take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (5, Some(12)));
        assert!(!take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
    }

    #[test]
    fn focus_acknowledgement_does_not_echo_success_or_denial() {
        for active in [false, true] {
            let info = WindowInfo {
                active,
                focus_ack: 5,
                focus_ack_revision: 11,
                focus_revision: 11,
                ..Default::default()
            };
            let mut acknowledged = 4;
            let mut revision = Some(10);
            assert!(!take_remote_focus_change(
                false,
                &info,
                5,
                &mut acknowledged,
                &mut revision
            ));
            assert_eq!((acknowledged, revision), (5, Some(11)));
        }
    }

    #[test]
    fn merged_ack_and_later_native_activation_are_not_confused() {
        // The intermediate blur at revision 11 was replaced in the latest-value
        // channel by Shell's later activation. Both facts survive in one update.
        let info = WindowInfo {
            active: true,
            focus_ack: 5,
            focus_ack_revision: 11,
            focus_revision: 12,
            ..Default::default()
        };
        let mut acknowledged = 4;
        let mut revision = Some(10);
        assert!(take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (5, Some(12)));
        assert!(!take_remote_focus_change(
            false,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
    }

    #[test]
    fn newer_local_intent_blocks_old_remote_activation_until_settlement() {
        let mut info = WindowInfo {
            active: true,
            focus_ack: 5,
            focus_ack_revision: 11,
            focus_revision: 12,
            ..Default::default()
        };
        let mut acknowledged = 4;
        let mut revision = Some(10);
        assert!(!take_remote_focus_change(
            false,
            &info,
            6,
            &mut acknowledged,
            &mut revision
        ));
        // Request 6 is denied: its current state is an acknowledgement, not an
        // independent request to activate the local window.
        info.focus_ack = 6;
        info.focus_ack_revision = 12;
        assert!(!take_remote_focus_change(
            false,
            &info,
            6,
            &mut acknowledged,
            &mut revision
        ));
        info.active = false;
        info.focus_revision = 13;
        assert!(take_remote_focus_change(
            false,
            &info,
            6,
            &mut acknowledged,
            &mut revision
        ));
    }

    #[test]
    fn cancelling_held_preview_supersedes_its_deferred_activation() {
        let mut info = WindowInfo {
            active: true,
            focus_ack: 5,
            focus_ack_revision: 11,
            focus_revision: 12,
            ..Default::default()
        };
        let mut acknowledged = 4;
        let mut revision = Some(10);
        assert!(!take_remote_focus_change(
            true,
            &info,
            5,
            &mut acknowledged,
            &mut revision
        ));
        // Owner was already inactive. Choosing another external foreground
        // still issues request 6 after Blur, before consuming this same update.
        assert!(!take_remote_focus_change(
            false,
            &info,
            6,
            &mut acknowledged,
            &mut revision
        ));
        info.active = false;
        info.focus_ack = 6;
        info.focus_ack_revision = 13;
        info.focus_revision = 13;
        assert!(!take_remote_focus_change(
            false,
            &info,
            6,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (6, Some(13)));
    }

    #[test]
    fn restored_ack_baseline_and_old_snapshots_cannot_reactivate_client() {
        let info = WindowInfo {
            active: true,
            focus_ack: 8,
            focus_ack_revision: 21,
            focus_revision: 21,
            ..Default::default()
        };
        let mut acknowledged = 8;
        let mut revision = Some(20);
        assert!(!take_remote_focus_change(
            false,
            &info,
            8,
            &mut acknowledged,
            &mut revision
        ));
        let old = WindowInfo {
            focus_ack: 7,
            focus_ack_revision: 19,
            focus_revision: 20,
            ..info
        };
        assert!(!take_remote_focus_change(
            false,
            &old,
            8,
            &mut acknowledged,
            &mut revision
        ));
        assert_eq!((acknowledged, revision), (8, Some(21)));
    }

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
