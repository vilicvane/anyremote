use crate::{client::Wake, transport::monotonic_ns};
use anyhow::{Result, ensure};
use anyremote_windows_graphics::{Device, Image, PixelFormat};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_FAILED, WPARAM},
        Graphics::{
            Direct3D11::{D3D11_BOX, ID3D11Texture2D},
            Dxgi::{Common::*, *},
            Gdi::*,
        },
        System::Threading::GetCurrentThreadId,
        UI::{
            HiDpi::*,
            Input::{
                Ime::{IACE_CHILDREN, ImmAssociateContextEx},
                KeyboardAndMouse::*,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, PCWSTR, w},
};

const WAKE: u32 = WM_APP + 93;
const MAX_EVENTS: usize = 256;
const OVERLAY_ID: i32 = 101;
const RECONNECT_ID: i32 = 102;
pub(super) enum Event {
    Key {
        virtual_key: u16,
        scan: u8,
        extended: bool,
        down: bool,
        repeat: bool,
    },
    Move([i32; 2]),
    Button([i32; 2], u8, bool),
    Wheel([i32; 2], i16, bool),
    Focus(bool),
    CaptureLost,
    Overflow,
    Close,
    Reconnect,
    Redraw,
}
thread_local! {
    static EVENTS:RefCell<VecDeque<Event>>=const {RefCell::new(VecDeque::new())};
    static RELEASING_CAPTURE:Cell<bool>=const {Cell::new(false)};
}
fn enqueue(event: Event) {
    EVENTS.with_borrow_mut(|queue| {
        if matches!(queue.front(), Some(Event::Overflow)) {
            return;
        }
        if matches!(event, Event::Move(_)) && matches!(queue.back(), Some(Event::Move(_))) {
            queue.pop_back();
        }
        if queue.len() >= MAX_EVENTS {
            queue.clear();
            queue.push_back(Event::Overflow);
        } else {
            queue.push_back(event);
        }
    });
}
fn point(value: LPARAM) -> [i32; 2] {
    [i32::from(value.0 as i16), i32::from((value.0 >> 16) as i16)]
}

fn reconnect_key(message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    if wparam.0 != usize::from(VK_F5.0)
        || !matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
    {
        return false;
    }

    if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) && lparam.0 & (1 << 30) == 0 {
        enqueue(Event::Reconnect);
    }
    true
}

fn layout_overlay(hwnd: HWND) -> Result<()> {
    // SAFETY: every handle queried here belongs to our window and remains on this thread.
    unsafe {
        let overlay = GetDlgItem(Some(hwnd), OVERLAY_ID)?;
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect)?;
        SetWindowPos(
            overlay,
            Some(HWND_TOP),
            0,
            0,
            rect.right.max(0),
            rect.bottom.max(0),
            SWP_NOACTIVATE,
        )?;
    }
    Ok(())
}

fn layout_reconnect(hwnd: HWND) -> Result<()> {
    // SAFETY: resize only the button owned by our overlay, using its current DPI.
    unsafe {
        let button = GetDlgItem(Some(hwnd), RECONNECT_ID)?;
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect)?;
        let scale = |value: i32| (value * GetDpiForWindow(hwnd) as i32 / 96).max(1);
        let width = scale(180).min(rect.right.max(0));
        let height = scale(36).min(rect.bottom.max(0));
        SetWindowPos(
            button,
            None,
            ((rect.right - width) / 2).max(0),
            (rect.bottom - height - scale(24)).max(0),
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )?;
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
    Ok(())
}

unsafe extern "system" fn overlay_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COMMAND
            if (wparam.0 & 0xffff) as i32 == RECONNECT_ID
                && (wparam.0 >> 16) as u32 == BN_CLICKED =>
        {
            enqueue(Event::Reconnect);
            return LRESULT(0);
        }
        WM_SIZE => {
            let _ = layout_reconnect(hwnd);
        }
        WM_LBUTTONDOWN => {
            // SAFETY: a physical click on the local placeholder focuses only our parent.
            unsafe {
                if let Ok(parent) = GetParent(hwnd) {
                    let _ = SetFocus(Some(parent));
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => return LRESULT(0),
        WM_PAINT => {
            // SAFETY: paired paint on this opaque child; all GDI objects are borrowed system
            // objects. The old swapchain is fully covered until a new frame has been presented.
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                FillRect(dc, &rect, GetSysColorBrush(COLOR_WINDOW));
                let font = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
                SetTextColor(dc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
                SetBkMode(dc, TRANSPARENT);
                let mut text = vec![0; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
                let length = GetWindowTextW(hwnd, &mut text);
                text.truncate(length.max(0) as usize);
                let scale = |value: i32| value * GetDpiForWindow(hwnd) as i32 / 96;
                let padding = scale(24);
                let mut text_rect = RECT {
                    left: padding.min(rect.right / 2),
                    top: padding,
                    right: (rect.right - padding).max(rect.right / 2),
                    bottom: (rect.bottom - scale(84)).max(padding),
                };
                DrawTextW(
                    dc,
                    &mut text,
                    &mut text_rect,
                    DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
                );
                SelectObject(dc, font);
                let _ = EndPaint(hwnd, &paint);
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        _ => (),
    }
    // SAFETY: normal handling for our child HWND; mouse events do not reach remote input.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            if reconnect_key(message, wparam, lparam) {
                return LRESULT(0);
            }
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            enqueue(Event::Key {
                virtual_key: wparam.0 as u16,
                scan: ((lparam.0 >> 16) & 255) as u8,
                extended: lparam.0 & (1 << 24) != 0,
                down,
                repeat: down && lparam.0 & (1 << 30) != 0,
            });
            return LRESULT(0);
        }
        WM_CHAR | WM_SYSCHAR => return LRESULT(0), // No duplicate text or IME claims in this performance window.
        WM_MOUSEMOVE => enqueue(Event::Move(point(lparam))),
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP => {
            let down = matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN);
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => 0,
                WM_RBUTTONDOWN | WM_RBUTTONUP => 1,
                _ => 2,
            };
            // SAFETY: focus/capture only our window and only after its physical click.
            unsafe {
                if down {
                    let _ = SetFocus(Some(hwnd));
                    SetCapture(hwnd);
                } else if wparam.0 & 0x13 == 0 && GetCapture() == hwnd {
                    RELEASING_CAPTURE.set(true);
                    let _ = ReleaseCapture();
                    RELEASING_CAPTURE.set(false);
                }
            }
            enqueue(Event::Button(point(lparam), button, down));
            return LRESULT(0);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let xy = point(lparam);
            let mut point = POINT { x: xy[0], y: xy[1] };
            // SAFETY: screen coordinates supplied by Windows are converted for this live HWND.
            if unsafe { ScreenToClient(hwnd, &mut point) }.as_bool() {
                enqueue(Event::Wheel(
                    [point.x, point.y],
                    (wparam.0 >> 16) as i16,
                    message == WM_MOUSEHWHEEL,
                ));
            }
            return LRESULT(0);
        }
        WM_SETFOCUS => enqueue(Event::Focus(true)),
        WM_KILLFOCUS => enqueue(Event::Focus(false)),
        WM_CAPTURECHANGED if !RELEASING_CAPTURE.get() => enqueue(Event::CaptureLost),
        WM_CLOSE => {
            enqueue(Event::Close);
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            // SAFETY: Windows provides the suggested RECT for the lifetime of this callback.
            let rect = unsafe { *(lparam.0 as *const RECT) };
            // SAFETY: reposition only the application-owned HWND, without activation.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = layout_overlay(hwnd);
                if let Ok(overlay) = GetDlgItem(Some(hwnd), OVERLAY_ID) {
                    let _ = layout_reconnect(overlay);
                }
            }
            return LRESULT(0);
        }
        WM_SIZE => {
            // WM_SIZE also arrives before the overlay is constructed.
            let _ = layout_overlay(hwnd);
        }
        WM_PAINT => {
            // SAFETY: paired paint validation. Pixels are owned by DXGI, never CPU blitted.
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
            }
            enqueue(Event::Redraw);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        _ => (),
    }
    // SAFETY: untouched native message arguments forwarded to their default handler.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

pub(super) struct Window {
    hwnd: HWND,
    overlay: HWND,
    reconnect: HWND,
    thread_id: u32,
    previous_dpi: DPI_AWARENESS_CONTEXT,
    status: RefCell<String>,
    foreground_attempted: bool,
    foreground_attempt_succeeded: bool,
    taskbar_flash_requested: bool,
    taskbar_flash_previous_active: Option<bool>,
}
impl Window {
    pub fn new(interactive: bool) -> Result<Self> {
        // SAFETY: per-thread physical pixel coordinates are set before creating our own window.
        let previous_dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(
            !previous_dpi.0.is_null(),
            "could not set per-monitor DPI context"
        );
        let result = (|| -> Result<Self> {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                lpszClassName: w!("AnyRemoteMacVideoLab"),
                // SAFETY: shared system cursor outlives this class.
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
                ..Default::default()
            };
            // SAFETY: class and callback have static lifetime.
            ensure!(
                unsafe { RegisterClassW(&class) } != 0,
                "could not register video window class"
            );
            // SAFETY: creates only our top-level GUI window on the owning thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class.lpszClassName,
                    w!(
                        "AnyRemote H.264 lab — F5 Reconnect / F6 Claim / F7 Release / F8 Activate — Ctrl→Cmd — no IME"
                    ),
                    WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    1120,
                    760,
                    None,
                    None,
                    None,
                    None,
                )?
            };
            // SAFETY: create the message queue before a network/decoder thread can post a wake.
            let thread_id = unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                GetCurrentThreadId()
            };
            let mut window = Self {
                hwnd,
                overlay: HWND::default(),
                reconnect: HWND::default(),
                thread_id,
                previous_dpi,
                status: RefCell::new(String::new()),
                foreground_attempted: false,
                foreground_attempt_succeeded: false,
                taskbar_flash_requested: false,
                taskbar_flash_previous_active: None,
            };
            let overlay_class = WNDCLASSW {
                lpfnWndProc: Some(overlay_procedure),
                lpszClassName: w!("AnyRemoteMacVideoPlaceholder"),
                // SAFETY: shared system cursor and brush outlive this child class.
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
                hbrBackground: unsafe { GetSysColorBrush(COLOR_WINDOW) },
                ..Default::default()
            };
            // SAFETY: static callback/class strings; children are destroyed with their parent.
            unsafe {
                ensure!(
                    RegisterClassW(&overlay_class) != 0,
                    "could not register video placeholder class"
                );
                window.overlay = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    overlay_class.lpszClassName,
                    w!("Connecting…\nF5: restart connection   Close window: cancel"),
                    WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
                    0,
                    0,
                    0,
                    0,
                    Some(hwnd),
                    Some(HMENU(OVERLAY_ID as usize as *mut _)),
                    None,
                    None,
                )?;
                window.reconnect = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    w!("Reconnect (F5)"),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    0,
                    0,
                    0,
                    0,
                    Some(window.overlay),
                    Some(HMENU(RECONNECT_ID as usize as *mut _)),
                    None,
                    None,
                )?;
                SendMessageW(
                    window.reconnect,
                    WM_SETFONT,
                    Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)),
                    Some(LPARAM(1)),
                );
            }
            layout_overlay(hwnd)?;
            layout_reconnect(window.overlay)?;
            // SAFETY: disassociate IME only from this newly created performance
            // window. The separate JPEG/IME viewer keeps its native candidates.
            ensure!(
                unsafe { ImmAssociateContextEx(hwnd, Default::default(), IACE_CHILDREN) }.as_bool(),
                "could not disable IME for performance-only window"
            );
            // SAFETY: only an interactive launch asks for foreground, once. Unattended
            // samples retain their previous no-activation/no-z-order-change behavior.
            unsafe {
                if interactive {
                    let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                }
                // An unattended sample is shown without activation. The first ShowWindow
                // of an interactive launch can also obey hidden STARTUPINFO instead.
                if !interactive || !IsWindowVisible(hwnd).as_bool() {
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
                if interactive {
                    window.foreground_attempted = true;
                    window.foreground_attempt_succeeded = SetForegroundWindow(hwnd).as_bool();
                    if !window.foreground_attempt_succeeded {
                        let previous_active = FlashWindowEx(&FLASHWINFO {
                            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                            hwnd,
                            dwFlags: FLASHW_TRAY,
                            uCount: 3,
                            dwTimeout: 0,
                        })
                        .as_bool();
                        window.taskbar_flash_requested = true;
                        window.taskbar_flash_previous_active = Some(previous_active);
                    }
                }
            }
            Ok(window)
        })();
        if result.is_err() {
            // SAFETY: restore this thread's previous context if construction failed.
            unsafe {
                SetThreadDpiAwarenessContext(previous_dpi);
            }
        }
        result
    }
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
    pub fn wake(&self) -> Wake {
        let id = self.thread_id;
        Arc::new(move || {
            // SAFETY: integer-only wake payload; a late wake after destruction is harmless.
            unsafe {
                let _ = PostThreadMessageW(id, WAKE, WPARAM(0), LPARAM(0));
            }
        })
    }
    pub fn size(&self) -> Result<[u32; 2]> {
        let mut rect = RECT::default();
        // SAFETY: query our live owned HWND.
        unsafe {
            GetClientRect(self.hwnd, &mut rect)?;
        }
        Ok([
            (rect.right - rect.left).max(0) as u32,
            (rect.bottom - rect.top).max(0) as u32,
        ])
    }
    pub fn status(&self, status: &str) -> Result<()> {
        if *self.status.borrow() == status {
            return Ok(());
        }
        let title: Vec<u16> = format!(
            "AnyRemote H.264 — {status} — F5 Reconnect / F6 Claim / F7 Release / F8 Activate — Ctrl→Cmd — no IME\0"
        )
        .encode_utf16()
        .collect();
        // SAFETY: title is null terminated and is copied by Windows before returning.
        unsafe {
            SetWindowTextW(self.hwnd, PCWSTR(title.as_ptr()))?;
        }
        *self.status.borrow_mut() = status.to_owned();
        Ok(())
    }
    pub fn placeholder(&self, message: &str, retry: bool) -> Result<()> {
        let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
        self.release_capture();
        // SAFETY: Windows copies the local string synchronously; only our overlay is shown.
        unsafe {
            SetWindowTextW(self.overlay, PCWSTR(text.as_ptr()))?;
            let _ = ShowWindow(self.reconnect, if retry { SW_SHOWNA } else { SW_HIDE });
            layout_overlay(self.hwnd)?;
            let _ = ShowWindow(self.overlay, SW_SHOWNA);
            let _ = InvalidateRect(Some(self.overlay), None, true);
            let _ = UpdateWindow(self.overlay);
        }
        Ok(())
    }

    /// The caller must present a frame from the new connection before uncovering the video.
    pub fn show_video(&self) -> Result<()> {
        // SAFETY: restore keyboard focus only when it belongs to the child we are hiding.
        // Do not take foreground focus back from any other window after a background reconnect.
        unsafe {
            let focus = GetFocus();
            let restore_focus = focus == self.overlay || IsChild(self.overlay, focus).as_bool();
            let _ = ShowWindow(self.overlay, SW_HIDE);
            if restore_focus {
                let _ = SetFocus(Some(self.hwnd));
            }
        }
        Ok(())
    }

    pub fn release_capture(&self) {
        // SAFETY: release only capture held by this window or one of its own controls.
        unsafe {
            let capture = GetCapture();
            if capture == self.hwnd || IsChild(self.hwnd, capture).as_bool() {
                RELEASING_CAPTURE.set(true);
                let _ = ReleaseCapture();
                RELEASING_CAPTURE.set(false);
            }
        }
    }

    pub fn diagnostics(&self) -> Result<serde_json::Value> {
        let mut rect = RECT::default();
        let mut client = RECT::default();
        // SAFETY: read only live window-manager state for this owned HWND.
        unsafe {
            GetWindowRect(self.hwnd, &mut rect)?;
            GetClientRect(self.hwnd, &mut client)?;
            let foreground = GetForegroundWindow();
            Ok(serde_json::json!({
                "hwnd": self.hwnd.0 as usize,
                "window_rect": {"left":rect.left,"top":rect.top,"right":rect.right,"bottom":rect.bottom},
                "client_size": [client.right, client.bottom],
                "visible": IsWindowVisible(self.hwnd).as_bool(),
                "iconic": IsIconic(self.hwnd).as_bool(),
                "foreground": foreground == self.hwnd,
                "foreground_hwnd": foreground.0 as usize,
                "foreground_attempted": self.foreground_attempted,
                "foreground_attempt_succeeded": self.foreground_attempt_succeeded,
                "taskbar_flash_requested": self.taskbar_flash_requested,
                // FlashWindowEx returns the previous active state, not success/failure.
                "taskbar_flash_previous_active": self.taskbar_flash_previous_active,
                "placeholder_visible": IsWindowVisible(self.overlay).as_bool(),
                "dpi": GetDpiForWindow(self.hwnd),
            }))
        }
    }

    pub fn drain(&self) -> Result<Vec<Event>> {
        // Bound each pass so a busy message source cannot starve control/decode receipts.
        for _ in 0..256 {
            let mut message = MSG::default();
            // SAFETY: stack MSG is live output; dispatch only this thread's normal message queue.
            unsafe {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if message.message == WM_QUIT {
                    enqueue(Event::Close);
                } else if message.message != WAKE {
                    // Intercept F5 before dispatch so a focused reconnect button cannot swallow
                    // it. Up/repeat messages are consumed too and never become Mac key events.
                    if (message.hwnd == self.hwnd || IsChild(self.hwnd, message.hwnd).as_bool())
                        && reconnect_key(message.message, message.wParam, message.lParam)
                    {
                        continue;
                    }
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        Ok(EVENTS.with_borrow_mut(|queue| queue.drain(..).collect()))
    }
    pub fn wait(&self, duration: Option<Duration>) -> Result<()> {
        let milliseconds = duration.map_or(u32::MAX, |duration| {
            duration.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32
        });
        // SAFETY: waits for this thread's input or the nearest actual request/run deadline;
        // with no outstanding deadline, INFINITE keeps the user's window open.
        // No repeating frame timer or polling interval is introduced.
        let result = unsafe {
            MsgWaitForMultipleObjectsEx(None, milliseconds, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        ensure!(result != WAIT_FAILED, "Win32 message wait failed");
        Ok(())
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        self.release_capture();
        // SAFETY: called on owner thread after presenter/worker teardown; touch only our HWND/class.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(w!("AnyRemoteMacVideoPlaceholder"), None);
            let _ = UnregisterClassW(w!("AnyRemoteMacVideoLab"), None);
            SetThreadDpiAwarenessContext(self.previous_dpi);
        }
    }
}

pub(super) struct PresentTiming {
    pub submit_us: u64,
    pub present_us: u64,
    pub hresult: i32,
    pub submit_start_ns: u64,
    pub submit_end_ns: u64,
    pub present_start_ns: u64,
    pub present_end_ns: u64,
}
pub(super) struct Presenter {
    device: Arc<Device>,
    swap: IDXGISwapChain1,
    size: [u32; 2],
    last_image: Option<Image>,
}
impl Presenter {
    pub fn new(device: Arc<Device>, hwnd: HWND, size: [u32; 2]) -> Result<Self> {
        let dxgi: IDXGIDevice = device.raw().cast()?;
        // SAFETY: the live application HWND and device outlive the swapchain.
        let swap = unsafe {
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let swap = factory.CreateSwapChainForHwnd(
                device.raw(),
                hwnd,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: size[0],
                    Height: size[1],
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                },
                None,
                None,
            )?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            swap
        };
        Ok(Self {
            device,
            swap,
            size,
            last_image: None,
        })
    }
    pub fn redraw(&mut self) -> Result<Option<PresentTiming>> {
        let Some(image) = self.last_image.clone() else {
            return Ok(None);
        };
        self.present(&image).map(Some)
    }
    pub fn discard_image(&mut self) {
        self.last_image = None;
    }
    pub fn present(&mut self, image: &Image) -> Result<PresentTiming> {
        ensure!(
            image.format() == PixelFormat::Bgra8 && image.device().raw() == self.device.raw(),
            "presenter device/format mismatch"
        );
        let submit_start_ns = monotonic_ns();
        let submit = Instant::now();
        // SAFETY: all resources use the same D3D device; visible crop is validated by Image.
        // No back-buffer interface escapes, so ResizeBuffers has no outstanding buffer owner.
        unsafe {
            if self.size != image.size() {
                self.swap.ResizeBuffers(
                    0,
                    image.size()[0],
                    image.size()[1],
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.size = image.size();
            }
            let buffer: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let origin = image.origin();
            let region = D3D11_BOX {
                left: origin[0],
                top: origin[1],
                right: origin[0] + self.size[0],
                bottom: origin[1] + self.size[1],
                back: 1,
                ..Default::default()
            };
            self.device.with_context(|context| {
                context.CopySubresourceRegion(
                    &buffer,
                    0,
                    0,
                    0,
                    0,
                    image.texture(),
                    image.subresource(),
                    Some(&region),
                )
            });
            let submit_us = submit.elapsed().as_micros() as u64;
            let submit_end_ns = monotonic_ns();
            let started = Instant::now();
            let present_start_ns = monotonic_ns();
            let result = self.swap.Present(0, DXGI_PRESENT(0));
            let present_end_ns = monotonic_ns();
            let present_us = started.elapsed().as_micros() as u64;
            result.ok()?;
            self.last_image = Some(image.clone());
            Ok(PresentTiming {
                submit_us,
                present_us,
                hresult: result.0,
                submit_start_ns,
                submit_end_ns,
                present_start_ns,
                present_end_ns,
            })
        }
    }
}

/// Swapchain stretches to the complete client area. Input applies the exact
/// inverse scaling. Captured drags clamp outside positions to the last pixel.
pub(super) fn map_point(point: [i32; 2], client: [u32; 2], source: [u32; 2]) -> Option<[f64; 2]> {
    if client.contains(&0) || source.contains(&0) {
        return None;
    }
    Some(std::array::from_fn(|axis| {
        (f64::from(point[axis]) * f64::from(source[axis]) / f64::from(client[axis]))
            .clamp(0.0, f64::from(source[axis]) - 0.001)
    }))
}

/// Physical US-position mapping, matching the existing lab's Mac virtual keys.
/// Ctrl explicitly maps to Command; Alt to Option; Windows to Control. No text/IME inference.
pub(super) fn mac_key(virtual_key: u16, scan: u8, extended: bool) -> Option<u16> {
    Some(match virtual_key {
        0x10 => {
            if scan == 0x36 {
                60
            } else {
                56
            }
        }
        0x11 => {
            if extended {
                54
            } else {
                55
            }
        }
        0x12 => {
            if extended {
                61
            } else {
                58
            }
        }
        0x5b => 59,
        0x5c => 62,
        0x25 => 123,
        0x26 => 126,
        0x27 => 124,
        0x28 => 125,
        0x24 => 115,
        0x23 => 119,
        0x21 => 116,
        0x22 => 121,
        0x2e => 117,
        0x08 => 51,
        0x09 => 48,
        0x0d => {
            if extended {
                76
            } else {
                36
            }
        }
        0x1b => 53,
        0x20 => 49,
        _ => match scan {
            0x1e => 0,
            0x1f => 1,
            0x20 => 2,
            0x21 => 3,
            0x23 => 4,
            0x22 => 5,
            0x2c => 6,
            0x2d => 7,
            0x2e => 8,
            0x2f => 9,
            0x30 => 11,
            0x10 => 12,
            0x11 => 13,
            0x12 => 14,
            0x13 => 15,
            0x15 => 16,
            0x14 => 17,
            0x02 => 18,
            0x03 => 19,
            0x04 => 20,
            0x05 => 21,
            0x07 => 22,
            0x06 => 23,
            0x0d => 24,
            0x0a => 25,
            0x08 => 26,
            0x0c => 27,
            0x09 => 28,
            0x0b => 29,
            0x1b => 30,
            0x18 => 31,
            0x16 => 32,
            0x1a => 33,
            0x17 => 34,
            0x19 => 35,
            0x26 => 37,
            0x24 => 38,
            0x28 => 39,
            0x25 => 40,
            0x27 => 41,
            0x2b => 42,
            0x33 => 43,
            0x35 => 44,
            0x31 => 45,
            0x32 => 46,
            0x34 => 47,
            0x29 => 50,
            0x3b => 122,
            0x3c => 120,
            0x3d => 99,
            0x3e => 118,
            0x3f => 96,
            0x43 => 101,
            0x44 => 109,
            0x57 => 103,
            0x58 => 111,
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reconnect_consumes_up_and_repeat_without_forwarding_remote_keys() {
        EVENTS.with_borrow_mut(VecDeque::clear);
        let key = WPARAM(usize::from(VK_F5.0));
        assert!(reconnect_key(WM_KEYDOWN, key, LPARAM(0)));
        assert!(reconnect_key(WM_KEYDOWN, key, LPARAM(1 << 30)));
        assert!(reconnect_key(WM_KEYUP, key, LPARAM(1 << 30)));
        assert!(!reconnect_key(
            WM_KEYDOWN,
            WPARAM(usize::from(VK_F6.0)),
            LPARAM(0)
        ));
        assert!(!reconnect_key(WM_MOUSEMOVE, key, LPARAM(0)));
        EVENTS.with_borrow_mut(|queue| {
            assert!(matches!(queue.pop_front(), Some(Event::Reconnect)));
            assert!(queue.is_empty());
        });
    }

    #[test]
    fn stretch_mapping_handles_dpi_resize_and_drag_exit() {
        assert_eq!(
            map_point([600, 300], [1200, 600], [2400, 1200]),
            Some([1200.0, 600.0])
        );
        assert_eq!(
            map_point([-1, 50], [100, 100], [200, 100]),
            Some([0.0, 50.0])
        );
        assert!(map_point([100, 100], [100, 100], [641, 359]).unwrap()[0] < 641.0);
        assert_eq!(map_point([0, 0], [0, 100], [1, 1]), None);
    }
    #[test]
    fn modifier_and_extended_keys_keep_explicit_mac_semantics() {
        assert_eq!(mac_key(0x11, 0x1d, false), Some(55));
        assert_eq!(mac_key(0x11, 0x1d, true), Some(54));
        assert_eq!(mac_key(0x0d, 0x1c, true), Some(76));
        assert_eq!(mac_key(0x10, 0x36, false), Some(60));
        assert_eq!(mac_key(0x41, 0x1e, false), Some(0));
    }
}
