//! A taskbar anchor for the pixel-preview experiment, without modifying Explorer.
//!
//! Windows has no public API to replace one taskbar group's interactive flyout.
//! This adapter covers only our own verified button with an almost transparent
//! input window. Its clicks manage only our own main window; Explorer is untouched.

use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

use anyhow::{Result, ensure};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            Com::*,
            LibraryLoader::GetModuleHandleW,
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
            Variant::VARIANT,
        },
        UI::{
            Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*,
            Shell::GetCurrentProcessExplicitAppUserModelID, WindowsAndMessaging::*,
        },
    },
    core::{BSTR, w},
};

pub const HOVER_WAKE: u32 = WM_APP + 0x5a3;
pub const HOVER_OPEN: u32 = WM_APP + 0x5a4;
/// HOVER_WAKE wParam: a button press occurred.
pub const BUTTON_DOWN: usize = 1;
/// HOVER_WAKE wParam: a button release occurred.
pub const BUTTON_UP: usize = 2;
/// HOVER_WAKE wParam: foreground, taskbar layout or display state changed.
pub const LAYOUT_CHANGED: usize = 4;
/// HOVER_WAKE wParam: left-button release, including outside the video popup.
pub const LEFT_BUTTON_UP: usize = 16;
/// HOVER_WAKE wParam: left-button press, ordered with LEFT_BUTTON_UP.
pub const LEFT_BUTTON_DOWN: usize = 32;
/// The observed edge was inside the UI thread's published popup rectangle.
/// The owner must still validate its epoch, actual HWND hit, and pixel alpha.
pub const OVER_POPUP: usize = 64;
const EDGE_FLAG_BITS: u32 = 8;
const EDGE_FLAGS: usize = (1 << EDGE_FLAG_BITS) - 1;
// Defined in CommCtrl.h; this module otherwise does not require common controls.
const WM_MOUSELEAVE: u32 = 0x02A3;

fn encode_mouse_point(point: POINT) -> LPARAM {
    LPARAM(((point.x as u32 as u64) | ((point.y as u32 as u64) << 32)) as isize)
}

/// Decode an observed button edge's physical screen position. The experiment
/// is x64, so both signed coordinates retain all 32 bits (including negatives).
pub fn decode_mouse_point(value: LPARAM) -> POINT {
    POINT {
        x: value.0 as u64 as u32 as i32,
        y: ((value.0 as u64) >> 32) as u32 as i32,
    }
}

pub fn decode_mouse_edge(value: usize) -> (usize, usize) {
    (value & EDGE_FLAGS, value >> EDGE_FLAG_BITS)
}

#[derive(Default)]
struct PopupSnapshot {
    epoch: AtomicUsize,
    left: AtomicI32,
    top: AtomicI32,
    right: AtomicI32,
    bottom: AtomicI32,
}

impl PopupSnapshot {
    // One UI-thread writer. Sequential consistency makes a matching even epoch
    // an indivisible geometry snapshot; the hook never waits for that writer.
    fn publish(&self, rect: Option<RECT>) -> usize {
        // A queued edge may survive detach/reattach of the same owner HWND.
        // Allocate epochs across anchors so that it cannot hit the new popup.
        static NEXT_EPOCH: AtomicUsize = AtomicUsize::new(2);
        let epoch = NEXT_EPOCH.fetch_add(2, Ordering::SeqCst);
        self.epoch.store(epoch | 1, Ordering::SeqCst);
        let rect = rect.unwrap_or_default();
        self.left.store(rect.left, Ordering::SeqCst);
        self.top.store(rect.top, Ordering::SeqCst);
        self.right.store(rect.right, Ordering::SeqCst);
        self.bottom.store(rect.bottom, Ordering::SeqCst);
        self.epoch.store(epoch, Ordering::SeqCst);
        epoch
    }

    fn edge(&self, mut flags: usize, point: POINT) -> usize {
        let epoch = self.epoch.load(Ordering::SeqCst);
        if epoch & 1 != 0 {
            return flags;
        }
        let rect = RECT {
            left: self.left.load(Ordering::SeqCst),
            top: self.top.load(Ordering::SeqCst),
            right: self.right.load(Ordering::SeqCst),
            bottom: self.bottom.load(Ordering::SeqCst),
        };
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return flags;
        }
        if contains(rect, point) {
            flags |= OVER_POPUP;
        }
        flags | (epoch << EDGE_FLAG_BITS)
    }
}

struct Signals {
    owner: isize,
    popup: PopupSnapshot,
    pending_move: AtomicBool,
    layout_dirty: AtomicBool,
    bar: AtomicIsize,
}

impl Signals {
    fn post(&self, flags: usize) {
        self.post_at(flags, LPARAM(0));
    }

    fn post_at(&self, flags: usize, point: LPARAM) {
        if flags != 0 || !self.pending_move.swap(true, Ordering::AcqRel) {
            let result = unsafe {
                PostMessageW(
                    Some(HWND(self.owner as _)),
                    HOVER_WAKE,
                    WPARAM(flags),
                    point,
                )
            };
            if result.is_err() && flags == 0 {
                self.pending_move.store(false, Ordering::Release);
            }
        }
    }
}

thread_local! {
    static HOOK_SIGNALS: RefCell<Option<Arc<Signals>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn mouse_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 {
        let mouse = unsafe { &*(data.0 as *const MSLLHOOKSTRUCT) };
        let flags = match message.0 as u32 {
            WM_LBUTTONDOWN => BUTTON_DOWN | LEFT_BUTTON_DOWN,
            WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => BUTTON_DOWN,
            WM_LBUTTONUP => BUTTON_UP | LEFT_BUTTON_UP,
            WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => BUTTON_UP,
            _ => 0,
        };
        HOOK_SIGNALS.with(|slot| {
            if let Some(signals) = slot.borrow().as_ref() {
                if flags == 0 {
                    signals.post(0);
                } else {
                    // Never call cross-thread hit testing inside WH_MOUSE_LL.
                    // The UI thread owns authoritative HWND/alpha validation.
                    signals.post_at(
                        signals.popup.edge(flags, mouse.pt),
                        encode_mouse_point(mouse.pt),
                    );
                }
            }
        });
    }
    unsafe { CallNextHookEx(None, code, message, data) }
}
unsafe extern "system" fn event_hook(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    HOOK_SIGNALS.with(|slot| {
        if let Some(signals) = slot.borrow().as_ref() {
            let bar = HWND(signals.bar.load(Ordering::Acquire) as _);
            let layout =
                window == bar || (!bar.is_invalid() && unsafe { IsChild(bar, window).as_bool() });
            if event == EVENT_SYSTEM_FOREGROUND || layout {
                if layout {
                    signals.layout_dirty.store(true, Ordering::Release);
                }
                signals.post(LAYOUT_CHANGED);
            }
        }
    });
}

struct Observer {
    id: u32,
    thread: Option<thread::JoinHandle<()>>,
}

impl Observer {
    fn start(signals: Arc<Signals>) -> Result<Self> {
        let (ready, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("taskbar-hover-events".into())
            .spawn(move || unsafe {
                let previous_dpi =
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                if previous_dpi.0.is_null() {
                    let _ = ready.send(Err("Cannot set mouse observer DPI context".into()));
                    return;
                }
                let _dpi = ObserverDpi(previous_dpi);
                HOOK_SIGNALS.with(|slot| *slot.borrow_mut() = Some(signals));
                // Create the queue before publishing the thread ID used for shutdown.
                let mut message = MSG::default();
                let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                let mouse = match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) {
                    Ok(mouse) => mouse,
                    Err(error) => {
                        let _ = ready.send(Err(error.to_string()));
                        return;
                    }
                };
                let foreground = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(event_hook),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                );
                let layout = SetWinEventHook(
                    EVENT_OBJECT_CREATE,
                    EVENT_OBJECT_LOCATIONCHANGE,
                    None,
                    Some(event_hook),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                );
                if foreground.is_invalid() || layout.is_invalid() {
                    let _ = UnhookWindowsHookEx(mouse);
                    if !foreground.is_invalid() {
                        let _ = UnhookWinEvent(foreground);
                    }
                    if !layout.is_invalid() {
                        let _ = UnhookWinEvent(layout);
                    }
                    let _ = ready.send(Err("Cannot observe taskbar lifecycle events".into()));
                    return;
                }
                let _ = ready.send(Ok(GetCurrentThreadId()));
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                let _ = UnhookWindowsHookEx(mouse);
                let _ = UnhookWinEvent(foreground);
                let _ = UnhookWinEvent(layout);
                HOOK_SIGNALS.with(|slot| *slot.borrow_mut() = None);
            })?;
        let id = match receiver.recv()? {
            Ok(id) => id,
            Err(error) => {
                let _ = thread.join();
                anyhow::bail!(error);
            }
        };
        Ok(Self {
            id,
            thread: Some(thread),
        })
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct ComScope(bool);

struct ObserverDpi(DPI_AWARENESS_CONTEXT);

impl Drop for ObserverDpi {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

impl ComScope {
    fn new() -> Result<Self> {
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        result.ok()?;
        Ok(Self(true))
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Clone, Copy)]
struct ButtonGesture {
    start: POINT,
    right: bool,
}

struct ShieldState {
    signals: Arc<Signals>,
    hovered: AtomicBool,
    gesture: Cell<Option<ButtonGesture>>,
    taskbar_created: u32,
}

impl ShieldState {
    fn cancel_gesture(&self, window: HWND) {
        if self.gesture.take().is_some() && unsafe { GetCapture() } == window {
            let _ = unsafe { ReleaseCapture() };
        }
    }

    fn moved(&self, window: HWND, point: POINT) {
        if let Some(gesture) = self.gesture.get() {
            let mut bounds = RECT::default();
            let valid =
                unsafe { GetClientRect(window, &mut bounds) }.is_ok() && contains(bounds, point);
            let dragged = i64::from(point.x).abs_diff(i64::from(gesture.start.x))
                > unsafe { GetSystemMetrics(SM_CXDRAG) }.max(1) as u64
                || i64::from(point.y).abs_diff(i64::from(gesture.start.y))
                    > unsafe { GetSystemMetrics(SM_CYDRAG) }.max(1) as u64;
            if !valid || dragged {
                self.cancel_gesture(window);
            }
        }
    }

    fn activate_owner(&self) {
        let owner = HWND(self.signals.owner as _);
        unsafe {
            if IsIconic(owner).as_bool() {
                let _ = ShowWindow(owner, SW_RESTORE);
                let _ = SetForegroundWindow(owner);
                eprintln!("taskbar_owner_action restore");
            } else if GetForegroundWindow() == owner {
                let _ = ShowWindow(owner, SW_MINIMIZE);
                eprintln!("taskbar_owner_action minimize");
            } else {
                let _ = ShowWindow(owner, SW_SHOW);
                let _ = SetForegroundWindow(owner);
                eprintln!("taskbar_owner_action activate");
            }
        }
    }

    fn show_system_menu(&self, window: HWND, mut point: POINT) {
        let owner = HWND(self.signals.owner as _);
        unsafe {
            if !ClientToScreen(window, &mut point).as_bool() {
                return;
            }
            let menu = GetSystemMenu(owner, false);
            if menu.is_invalid() {
                return;
            }
            let _ = SetForegroundWindow(owner);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                owner,
                None,
            )
            .0 as usize;
            if command != 0 {
                let _ = PostMessageW(Some(owner), WM_SYSCOMMAND, WPARAM(command), LPARAM(0));
            }
            let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

fn client_mouse_point(position: LPARAM) -> POINT {
    POINT {
        x: position.0 as u16 as i16 as i32,
        y: (position.0 >> 16) as u16 as i16 as i32,
    }
}

unsafe extern "system" fn shield_proc(
    window: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(long.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const ShieldState;
    if pointer.is_null() {
        return unsafe { DefWindowProcW(window, message, word, long) };
    }
    let state = unsafe { &*pointer };
    if message == state.taskbar_created || matches!(message, WM_DISPLAYCHANGE | WM_SETTINGCHANGE) {
        state.cancel_gesture(window);
        let _ = unsafe { ShowWindow(window, SW_HIDE) };
        state.signals.layout_dirty.store(true, Ordering::Release);
        state.signals.post(LAYOUT_CHANGED);
    }
    match message {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            state.gesture.set(Some(ButtonGesture {
                start: client_mouse_point(long),
                right: message == WM_RBUTTONDOWN,
            }));
            unsafe {
                SetCapture(window);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let point = client_mouse_point(long);
            state.moved(window, point);
            let gesture = state.gesture.take();
            if unsafe { GetCapture() } == window {
                let _ = unsafe { ReleaseCapture() };
            }
            if let Some(gesture) = gesture
                && gesture.right == (message == WM_RBUTTONUP)
            {
                if gesture.right {
                    state.show_system_menu(window, point);
                } else {
                    state.activate_owner();
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            state.gesture.set(None);
            LRESULT(0)
        }
        WM_CANCELMODE => {
            state.cancel_gesture(window);
            LRESULT(0)
        }
        WM_SHOWWINDOW if word.0 == 0 => {
            state.cancel_gesture(window);
            state.hovered.store(false, Ordering::Release);
            unsafe { DefWindowProcW(window, message, word, long) }
        }
        WM_MOUSEMOVE => {
            state.moved(window, client_mouse_point(long));
            if !state.hovered.swap(true, Ordering::AcqRel) {
                let _ = unsafe {
                    TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: window,
                        dwHoverTime: 0,
                    })
                };
                let _ = unsafe {
                    PostMessageW(
                        Some(HWND(state.signals.owner as _)),
                        HOVER_OPEN,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            state.cancel_gesture(window);
            state.hovered.store(false, Ordering::Release);
            state.signals.post(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            state.cancel_gesture(window);
            unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, 0) };
            unsafe { DefWindowProcW(window, message, word, long) }
        }
        _ => unsafe { DefWindowProcW(window, message, word, long) },
    }
}
/// UI-thread-owned taskbar input anchor. Drop on the creating thread.
pub struct HoverAnchor {
    shield: HWND,
    shield_state: Box<ShieldState>,
    observer: Option<Observer>,
    automation: Option<IUIAutomation>,
    button: Option<IUIAutomationElement>,
    lookup_pending: bool,
    pointer_was_in_bar: bool,
    expected: String,
    rect: Option<RECT>,
    popup_geometry: Option<(RECT, u64)>,
    verified: Option<(ButtonGeometry, IUIAutomationElement)>,
    explicitly_suppressed: bool,
    instance: HINSTANCE,
    _com: ComScope,
}

#[derive(Clone, Copy, PartialEq)]
struct ButtonGeometry {
    bar: HWND,
    bar_rect: RECT,
    button_rect: RECT,
    dpi: u32,
}

/// UIA can briefly report old XAML-local bounds with the taskbar's new screen
/// origin during a DPI change. Check what is actually at the proposed point.
/// Callers must first hide any of their own input windows covering that point.
fn taskbar_button_hit_matches(
    automation: &IUIAutomation,
    button: &IUIAutomationElement,
    expected: &str,
    point: POINT,
) -> Result<bool> {
    unsafe {
        let walker = automation.RawViewWalker()?;
        let mut current = automation.ElementFromPoint(point);
        // A Shell button's raw-view ancestors are shallow. Bound a provider's
        // malformed or unexpectedly deep tree instead of blocking the UI thread.
        for _ in 0..32 {
            let Ok(element) = current else {
                return Ok(false);
            };
            if element.CurrentAutomationId()? == expected
                && automation.CompareElements(&element, button)?.as_bool()
            {
                return Ok(true);
            }
            current = walker.GetParentElement(&element);
        }
        Ok(false)
    }
}

fn contains(rect: RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn buttons_pressed() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 })
}

impl HoverAnchor {
    pub fn new(owner: HWND, app_id: &str, popup: HWND) -> Result<Self> {
        let com = ComScope::new()?;
        let app_id = app_id.strip_prefix("Appid: ").unwrap_or(app_id);
        let mut owner_process = 0;
        unsafe { GetWindowThreadProcessId(owner, Some(&mut owner_process)) };
        ensure!(
            owner_process == unsafe { GetCurrentProcessId() },
            "Taskbar owner must belong to this process"
        );
        let mut popup_process = 0;
        unsafe { GetWindowThreadProcessId(popup, Some(&mut popup_process)) };
        ensure!(
            popup_process == owner_process,
            "Popup must belong to the owner process"
        );
        let configured_id = unsafe { GetCurrentProcessExplicitAppUserModelID()? };
        let configured_text = unsafe { configured_id.to_string() };
        unsafe { CoTaskMemFree(Some(configured_id.0.cast())) };
        ensure!(
            configured_text? == app_id,
            "Taskbar identity must be this process's explicit AppUserModelID"
        );
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
        let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(shield_proc),
            hInstance: instance,
            lpszClassName: w!("AnyRemoteTaskbarHoverShield"),
            hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            ..Default::default()
        };
        ensure!(
            unsafe { RegisterClassW(&class) } != 0,
            "Cannot register taskbar hover window"
        );
        let signals = Arc::new(Signals {
            owner: owner.0 as isize,
            popup: PopupSnapshot::default(),
            pending_move: AtomicBool::new(false),
            layout_dirty: AtomicBool::new(true),
            bar: AtomicIsize::new(0),
        });
        let mut shield_state = Box::new(ShieldState {
            signals: signals.clone(),
            gesture: Cell::new(None),
            hovered: AtomicBool::new(false),
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        });
        let shield = match unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class.lpszClassName,
                w!("AnyRemote taskbar hover anchor"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                Some(instance),
                Some((&mut *shield_state as *mut ShieldState).cast()),
            )
        } {
            Ok(window) => window,
            Err(error) => {
                let _ = unsafe { UnregisterClassW(class.lpszClassName, Some(instance)) };
                return Err(error.into());
            }
        };
        let mut anchor = Self {
            shield,
            shield_state,
            observer: None,
            automation: Some(automation),
            button: None,
            lookup_pending: true,
            pointer_was_in_bar: false,
            expected: format!("Appid: {app_id}"),
            rect: None,
            popup_geometry: None,
            verified: None,
            explicitly_suppressed: false,
            instance,
            _com: com,
        };
        // Alpha zero would pass the mouse through and allow Explorer's preview.
        unsafe { SetLayeredWindowAttributes(shield, COLORREF(0), 1, LWA_ALPHA)? };
        anchor.observer = Some(Observer::start(signals)?);
        Ok(anchor)
    }

    pub fn button_rect(&self) -> Option<RECT> {
        self.rect
    }

    pub fn dpi(&self) -> u32 {
        unsafe { GetDpiForWindow(self.shield) }.max(96)
    }

    /// Publish only shown geometry. Hide/change invalidates already queued edges;
    /// normal content frames keep the same input lifetime.
    pub fn publish_popup(&mut self, geometry: Option<(RECT, u64)>) -> usize {
        if self.popup_geometry == geometry {
            return self.shield_state.signals.popup.epoch.load(Ordering::SeqCst);
        }
        self.popup_geometry = geometry;
        self.shield_state
            .signals
            .popup
            .publish(geometry.map(|(rect, _)| rect))
    }

    /// Explicitly refresh after the owner receives a Shell lifecycle message.
    /// Invalidating first hides the shield, so old coordinates never remain live.
    pub fn invalidate(&mut self) {
        self.shield_state
            .signals
            .layout_dirty
            .store(true, Ordering::Release);
        self.lookup_pending = true;
        self.rect = None;
        self.verified = None;
        let _ = unsafe { ShowWindow(self.shield, SW_HIDE) };
    }

    /// Hide the input shield and cancel its current gesture. Clearing suppression
    /// still waits for a held button gesture outside the shield to finish.
    pub fn suppress(&mut self, value: bool) {
        self.explicitly_suppressed = value;
        if value {
            let _ = unsafe { ShowWindow(self.shield, SW_HIDE) };
            self.shield_state.hovered.store(false, Ordering::Release);
        }
    }

    fn read_bounds(&mut self) -> Result<Option<RECT>> {
        unsafe {
            let Ok(bar) = FindWindowW(w!("Shell_TrayWnd"), None) else {
                return Ok(None);
            };
            if !IsWindowVisible(bar).as_bool() {
                return Ok(None);
            }
            let mut bar_rect = RECT::default();
            GetWindowRect(bar, &mut bar_rect)?;
            let mut pointer = POINT::default();
            GetCursorPos(&mut pointer)?;
            let in_bar = contains(bar_rect, pointer);
            if in_bar && !self.pointer_was_in_bar {
                self.lookup_pending = true;
            }
            self.pointer_was_in_bar = in_bar;
            let old_bar = self
                .shield_state
                .signals
                .bar
                .swap(bar.0 as isize, Ordering::AcqRel);
            let layout_dirty = self
                .shield_state
                .signals
                .layout_dirty
                .swap(false, Ordering::AcqRel);
            if old_bar != bar.0 as isize || layout_dirty {
                self.button = None;
                if old_bar != bar.0 as isize {
                    self.verified = None;
                }
                self.lookup_pending = true;
            }
            let automation = self
                .automation
                .as_ref()
                .expect("automation lives until Drop");
            if self.button.is_none() && self.lookup_pending {
                self.lookup_pending = false;
                let root = automation.ElementFromHandle(bar)?;
                let condition = automation.CreatePropertyCondition(
                    UIA_AutomationIdPropertyId,
                    &VARIANT::from(BSTR::from(self.expected.as_str())),
                )?;
                self.button = root.FindFirst(TreeScope_Descendants, &condition).ok();
            }
            let Some(button) = self.button.as_ref() else {
                return Ok(None);
            };
            if button.CurrentAutomationId()? != self.expected.as_str()
                || button.CurrentIsOffscreen()?.as_bool()
            {
                self.button = None;
                return Ok(None);
            }
            let rect = button.CurrentBoundingRectangle()?;
            if rect.right <= rect.left
                || rect.bottom <= rect.top
                || rect.left < bar_rect.left
                || rect.top < bar_rect.top
                || rect.right > bar_rect.right
                || rect.bottom > bar_rect.bottom
            {
                return Ok(None);
            }
            // This adapter deliberately supports the ordinary, visible bottom bar.
            let monitor = MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut info).as_bool()
                || bar_rect.bottom != info.rcMonitor.bottom
                || bar_rect.top
                    < info.rcMonitor.top + (info.rcMonitor.bottom - info.rcMonitor.top) / 2
            {
                return Ok(None);
            }
            let foreground = GetForegroundWindow();
            if !foreground.is_invalid() && foreground != bar && foreground != self.shield {
                let mut foreground_rect = RECT::default();
                if GetWindowRect(foreground, &mut foreground_rect).is_ok()
                    && contains(
                        foreground_rect,
                        POINT {
                            x: (rect.left + rect.right) / 2,
                            y: (rect.top + rect.bottom) / 2,
                        },
                    )
                {
                    // Fail closed when a foreground fullscreen window covers this area.
                    return Ok(None);
                }
            }
            let geometry = ButtonGeometry {
                bar,
                bar_rect,
                button_rect: rect,
                dpi: GetDpiForWindow(bar),
            };
            let verified = match &self.verified {
                Some((old_geometry, old_button)) if *old_geometry == geometry => {
                    automation.CompareElements(old_button, button)?.as_bool()
                }
                _ => false,
            };
            if !verified || !IsWindowVisible(self.shield).as_bool() {
                // Hide only before a new validation/reveal. Hiding on every
                // mouse move would expose Explorer's own hover UI and cancel
                // complete clicks on an otherwise unchanged shield.
                self.verified = None;
                self.shield_state.cancel_gesture(self.shield);
                let _ = ShowWindow(self.shield, SW_HIDE);
                let center = POINT {
                    x: rect.left + (rect.right - rect.left) / 2,
                    y: rect.top + (rect.bottom - rect.top) / 2,
                };
                let hit = WindowFromPoint(center);
                if (hit != bar && !IsChild(bar, hit).as_bool())
                    || !taskbar_button_hit_matches(automation, button, &self.expected, center)?
                {
                    return Ok(None);
                }
                let mut latest_bar = RECT::default();
                GetWindowRect(bar, &mut latest_bar)?;
                if button.CurrentBoundingRectangle()? != rect
                    || latest_bar != bar_rect
                    || GetDpiForWindow(bar) != geometry.dpi
                    || button.CurrentIsOffscreen()?.as_bool()
                {
                    return Ok(None);
                }
                self.verified = Some((geometry, button.clone()));
            }
            Ok(Some(rect))
        }
    }

    /// Refresh the cached UIA element's identity and bounds. No full-tree walk is
    /// performed while that element remains valid. Call for every HOVER_WAKE and
    /// after the owner receives taskbar/display-change notifications.
    pub fn update(&mut self) -> Result<Option<RECT>> {
        self.shield_state
            .signals
            .pending_move
            .store(false, Ordering::Release);
        let bounds = match self.read_bounds() {
            Ok(bounds) => bounds,
            Err(error) => {
                self.button = None;
                self.rect = None;
                self.verified = None;
                self.lookup_pending = true;
                let _ = unsafe { ShowWindow(self.shield, SW_HIDE) };
                return Err(error.context("Cannot validate own taskbar button"));
            }
        };
        self.rect = bounds;
        let Some(rect) = bounds else {
            self.verified = None;
            let _ = unsafe { ShowWindow(self.shield, SW_HIDE) };
            return Ok(None);
        };
        let mut pointer = POINT::default();
        unsafe { GetCursorPos(&mut pointer)? };
        if !contains(rect, pointer) {
            self.shield_state.cancel_gesture(self.shield);
        }
        let pressed = buttons_pressed();
        // An existing shield keeps its own complete click. Do not reveal a
        // hidden shield in the middle of a gesture that began in another app.
        let owns_button =
            unsafe { IsWindowVisible(self.shield).as_bool() } && contains(rect, pointer);
        if self.explicitly_suppressed || (pressed && !owns_button) {
            self.shield_state.cancel_gesture(self.shield);
            let _ = unsafe { ShowWindow(self.shield, SW_HIDE) };
        } else {
            unsafe {
                SetWindowPos(
                    self.shield,
                    Some(HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )?
            };
        }
        Ok(Some(rect))
    }
}

impl Drop for HoverAnchor {
    fn drop(&mut self) {
        self.shield_state.signals.popup.publish(None);
        let _ = unsafe { ShowWindow(self.shield, SW_HIDE) };
        self.observer.take();
        let _ = unsafe { DestroyWindow(self.shield) };
        let _ = unsafe { UnregisterClassW(w!("AnyRemoteTaskbarHoverShield"), Some(self.instance)) };
        // Release UIA interfaces before this thread's COM apartment.
        self.verified.take();
        self.button.take();
        self.automation.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_edges_keep_lifetime_and_outside_release_coordinates() {
        let snapshot = PopupSnapshot::default();
        let inside = POINT { x: -50, y: 120 };
        let outside = POINT { x: -300, y: 600 };
        let rect = RECT {
            left: -100,
            top: 100,
            right: 0,
            bottom: 200,
        };
        let down = BUTTON_DOWN | LEFT_BUTTON_DOWN;
        let up = BUTTON_UP | LEFT_BUTTON_UP;
        assert_eq!(decode_mouse_edge(snapshot.edge(down, inside)), (down, 0));
        let shown = snapshot.publish(Some(rect));
        let old_down = snapshot.edge(down, inside);
        assert_eq!(decode_mouse_edge(old_down), (down | OVER_POPUP, shown));
        assert_eq!(decode_mouse_edge(snapshot.edge(up, outside)), (up, shown));
        assert_eq!(decode_mouse_point(encode_mouse_point(outside)), outside);

        let hidden = snapshot.publish(None);
        assert_ne!(hidden, shown);
        assert_eq!(
            decode_mouse_edge(snapshot.edge(down, inside)),
            (down, hidden)
        );
        let reopened = snapshot.publish(Some(rect));
        assert_ne!(reopened, shown);
        assert_ne!(decode_mouse_edge(old_down).1, reopened);
        let moved = snapshot.publish(Some(RECT {
            left: 100,
            right: 200,
            ..rect
        }));
        assert_ne!(moved, reopened);
        assert_eq!(
            decode_mouse_edge(snapshot.edge(down, inside)),
            (down, moved)
        );
    }

    #[test]
    fn unfinished_popup_publication_never_marks_an_edge_as_inside() {
        let snapshot = PopupSnapshot::default();
        snapshot.publish(Some(RECT {
            left: 10,
            top: 20,
            right: 100,
            bottom: 200,
        }));
        snapshot.epoch.fetch_add(1, Ordering::SeqCst);
        let down = BUTTON_DOWN | LEFT_BUTTON_DOWN;
        assert_eq!(
            decode_mouse_edge(snapshot.edge(down, POINT { x: 50, y: 50 })),
            (down, 0)
        );
    }

    #[test]
    fn replacement_anchor_cannot_reuse_a_queued_edge_epoch() {
        let old = PopupSnapshot::default();
        let new = PopupSnapshot::default();
        let rect = RECT {
            left: 10,
            top: 20,
            right: 100,
            bottom: 200,
        };
        old.publish(Some(rect));
        let edge = old.edge(BUTTON_DOWN | LEFT_BUTTON_DOWN, POINT { x: 50, y: 50 });
        assert_ne!(decode_mouse_edge(edge).1, new.publish(Some(rect)));
    }
}
