//! A bounded, event-driven adapter for one real Explorer thumbnail flyout.
use crate::activation_guard::{PanelActivationLease, PanelLifetime};
use crate::app_window::{AppMode, AppWindow};
use crate::{Command, Surface, Update};
use anyhow::{Context, Result, ensure};
use anyremote_windows_capture::{Capture, Target};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    ffi::c_void,
    io::Write,
    mem::ManuallyDrop,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering, fence},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        Security::{GetTokenInformation, TOKEN_QUERY, TokenUIAccess},
        System::{Com::*, Threading::*, Variant::VARIANT},
        UI::{Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{BOOL, BSTR, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, w},
};

const WAKE: u32 = WM_APP + 43;
const MAX_COMMANDS: usize = 64;
thread_local! { static EVENTS: RefCell<Weak<Shared>> = const { RefCell::new(Weak::new()) }; }

pub struct Options {
    pub target_window: u64,
    pub target_pid: u32,
    pub remote_display: bool,
    /// Observe APP metadata/focus while another client owns APP media and DPI.
    pub external_app: bool,
    pub app_id: String,
    pub monitor: bool,
    /// Save full diagnostic frames and inspect the raw XAML UIA tree.
    pub diagnostics: bool,
    /// Unique per-run Global event, used by the VM management stop command.
    pub stop_event: String,
    pub log: PathBuf,
}

fn validate_app_command(external_app: bool, command: &Command) -> Result<()> {
    ensure!(
        !external_app || !matches!(command, Command::Configure { .. }),
        "DPI is owned by the external APP host"
    );
    ensure!(
        !external_app || !matches!(command, Command::WindowPointer { .. }),
        "APP pointer input is owned by the external APP client"
    );
    Ok(())
}

fn acknowledge_input(update: &mut Update, request: u64) -> Result<()> {
    ensure!(
        request > update.input_ack,
        "input barrier must increase from the current snapshot"
    );
    update.input_ack = request;
    Ok(())
}

#[derive(Default)]
struct Pending {
    display_changed: bool,
    detached: bool,
    commands: VecDeque<Command>,
    cancel: bool,
    invalidated: BTreeSet<usize>,
    shown: BTreeSet<usize>,
    located: BTreeSet<usize>,
    invalidate_all: bool,
}
struct Shared {
    thread: u32,
    alive: AtomicBool,
    restoring: AtomicBool,
    connection_changed: tokio::sync::watch::Sender<()>,
    notified: AtomicBool,
    pending: Mutex<Pending>,
}
impl Shared {
    /// The restored snapshot must already be published before opening the gate.
    fn finish_restoration(&self) {
        self.restoring.store(false, Ordering::Release);
        self.connection_changed.send_replace(());
    }

    fn stop(&self) {
        self.alive.store(false, Ordering::Release);
        self.connection_changed.send_replace(());
    }

    fn wake(&self) -> Result<()> {
        if !self.notified.swap(true, Ordering::AcqRel) {
            // No borrowed pointers are carried across threads.
            if let Err(error) =
                unsafe { PostThreadMessageW(self.thread, WAKE, WPARAM(0), LPARAM(0)) }
            {
                self.notified.store(false, Ordering::Release);
                return Err(error.into());
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Controller(Arc<Shared>);
impl Controller {
    /// Wait for previous input/DPI cleanup and its final snapshot. The transport
    /// owns the handshake deadline; native state changes wake this wait directly.
    pub async fn wait_for_connection(&self) -> Result<()> {
        // Subscribe before checking so a completion between the check and await
        // remains visible. There is no polling or settling delay.
        let mut changed = self.0.connection_changed.subscribe();
        loop {
            ensure!(self.0.alive.load(Ordering::Acquire), "source stopped");
            if !self.0.restoring.load(Ordering::Acquire) {
                return Ok(());
            }
            changed.changed().await.context("source readiness closed")?;
        }
    }
    pub fn send(&self, command: Command) -> Result<()> {
        let mut pending = self.0.pending.lock().unwrap();
        ensure!(self.0.alive.load(Ordering::Acquire), "source stopped");
        ensure!(
            !self.0.restoring.load(Ordering::Acquire),
            "previous connection cleanup is incomplete; reconnect after restoration"
        );
        // Blur is an ordered boundary, not an out-of-band cancellation. A
        // completed click's UP must run before a later foreground change. The
        // independent cancel flag is reserved for paths which discard the whole
        // queue (overflow/disconnect), never a mixture of kept and removed input.
        if (matches!(command, Command::Move { .. })
            && matches!(pending.commands.back(), Some(Command::Move { .. })))
            || (matches!(command, Command::WindowPointer { down: None, .. })
                && matches!(
                    pending.commands.back(),
                    Some(Command::WindowPointer { down: None, .. })
                ))
        {
            *pending.commands.back_mut().unwrap() = command;
        } else if pending.commands.len() < MAX_COMMANDS {
            pending.commands.push_back(command);
        } else {
            pending.commands.clear();
            pending.cancel = true;
            drop(pending);
            self.0.wake()?;
            anyhow::bail!("input queue overflow; pending gesture cancelled");
        }
        drop(pending);
        self.0.wake()
    }
    /// Cancellation is an independent flag and cannot be lost to a full queue.
    pub fn disconnect(&self) {
        let mut pending = self.0.pending.lock().unwrap();
        if !self.0.alive.load(Ordering::Acquire) {
            return;
        }
        self.0.restoring.store(true, Ordering::Release);
        pending.commands.clear();
        pending.cancel = true;
        pending.detached = true;
        drop(pending);
        let _ = self.0.wake();
    }
}

unsafe extern "system" fn win_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND && object != OBJID_WINDOW.0 {
        return;
    }
    EVENTS.with_borrow(|weak| {
        if let Some(shared) = weak.upgrade() {
            if matches!(event, EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY) {
                let mut pending = shared.pending.lock().unwrap();
                if pending.invalidated.len() < 128 {
                    pending.invalidated.insert(hwnd.0 as usize);
                } else {
                    pending.invalidate_all = true;
                }
            }
            if event == EVENT_OBJECT_SHOW {
                let mut pending = shared.pending.lock().unwrap();
                if pending.shown.len() < 128 {
                    pending.shown.insert(hwnd.0 as usize);
                }
            }
            if event == EVENT_OBJECT_LOCATIONCHANGE {
                let mut pending = shared.pending.lock().unwrap();
                if pending.located.len() < 128 {
                    pending.located.insert(hwnd.0 as usize);
                }
            }
            let _ = shared.wake();
        }
    });
}

struct Hooks(Vec<HWINEVENTHOOK>);
impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in &self.0 {
            unsafe {
                let _ = UnhookWinEvent(*hook);
            }
        }
    }
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct StopEvent(HANDLE);
impl StopEvent {
    fn create(name: &str) -> Result<Self> {
        let suffix = name
            .strip_prefix("Global\\AnyRemote.ShellPreview.Stop.")
            .context("unexpected stop event namespace")?;
        ensure!(
            suffix.len() == 32 && suffix.bytes().all(|v| v.is_ascii_hexdigit()),
            "stop event must have a 32-hex run identifier"
        );
        let name = HSTRING::from(name);
        let handle = unsafe { CreateEventW(None, true, false, &name) }?;
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let event = Self(handle);
        ensure!(
            !already_exists,
            "stop event already exists; use a fresh run identifier"
        );
        Ok(event)
    }
}
impl Drop for StopEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut text = [0u16; 256];
    let count = unsafe { GetClassNameW(hwnd, &mut text) }.max(0) as usize;
    String::from_utf16_lossy(&text[..count])
}
fn pid(hwnd: HWND) -> u32 {
    let mut value = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut value));
    }
    value
}
fn native_rect(hwnd: HWND) -> Result<RECT> {
    let mut value = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut value)?;
    }
    ensure!(
        value.right > value.left && value.bottom > value.top,
        "empty panel"
    );
    Ok(value)
}
fn rect(hwnd: HWND) -> Result<RECT> {
    let mut value = RECT::default();
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut value as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        && value.right > value.left
        && value.bottom > value.top
    {
        Ok(value)
    } else {
        native_rect(hwnd)
    }
}
fn array(r: RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

fn near_button(bounds: RECT, button: RECT) -> bool {
    // This experiment's taskbar is at the bottom of the display. Never accept
    // the full-screen XAML island merely because it shares Explorer's PID.
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    let center = (button.left + button.right) / 2;
    width >= 120
        && (60..=720).contains(&height)
        && bounds.bottom <= button.top + 16
        && bounds.bottom >= button.top - 96
        && center >= bounds.left - 96
        && center <= bounds.right + 96
}

fn find_panel(explorer: u32, islands: &BTreeSet<usize>) -> Result<Option<HWND>> {
    struct Search {
        explorer: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, context: LPARAM) -> BOOL {
        let search = unsafe { &mut *(context.0 as *mut Search) };
        if pid(hwnd) == search.explorer && unsafe { IsWindowVisible(hwnd).as_bool() } {
            let name = class_name(hwnd).to_ascii_lowercase();
            // Restrict discovery to actual task-list thumbnail windows. Same
            // Explorer PID alone would enroll taskbar, desktop and folder UI.
            let classic = name.contains("thumbnail")
                && (name.contains("tasklist") || name.contains("taskbar"))
                && rect(hwnd).is_ok();
            // Xaml_WindowedPopupClass also hosts Search and APP tooltips.
            // Geometry alone cannot establish thumbnail-flyout identity.
            if classic {
                search.found = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut search = Search {
        explorer,
        found: None,
    };
    // EnumWindows returns false when our callback stops after the first match.
    let result = unsafe { EnumWindows(Some(visit), LPARAM((&mut search as *mut Search) as isize)) };
    if search.found.is_none() {
        result?;
    }
    if search.found.is_some() {
        return Ok(search.found);
    }
    // Modern Shell islands can raise WinEvent SHOW without appearing in
    // EnumWindows. Validate our per-Open event-owned handles directly.
    Ok(islands.iter().find_map(|raw| {
        let hwnd = HWND(*raw as *mut _);
        (unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() }
            && pid(hwnd) == explorer
            && class_name(hwnd) == "XamlExplorerHostIslandWindow"
            && rect(hwnd).is_ok())
        .then_some(hwnd)
    }))
}

fn save_bgra(path: &std::path::Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    let size = u32::try_from(pixels.len())?;
    let mut file = std::fs::File::create(path)?;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&(54 + size).to_le_bytes());
    header.extend_from_slice(&[0; 4]);
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&(width as i32).to_le_bytes());
    header.extend_from_slice(&(-(height as i32)).to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&32u16.to_le_bytes());
    header.extend_from_slice(&[0; 4]);
    header.extend_from_slice(&size.to_le_bytes());
    header.extend_from_slice(&[0; 16]);
    file.write_all(&header)?;
    file.write_all(pixels)?;
    Ok(())
}

// windows 0.62.2's generated implementation thunk drops this callback's borrowed
// [in] VARIANT. BoundingRectangle contains a SAFEARRAY: VariantClear here frees
// the caller's array and corrupts its heap when it later performs its own clear.
// Keep the published COM ABI, but suppress Drop immediately at the raw entry.
// https://github.com/microsoft/windows-rs/issues/3818
// https://github.com/microsoft/windows-rs/pull/3886
#[repr(C)]
struct TaskbarLayoutChanged {
    vtable: &'static IUIAutomationPropertyChangedEventHandler_Vtbl,
    references: AtomicU32,
    shared: Weak<Shared>,
}

impl TaskbarLayoutChanged {
    const VTABLE: IUIAutomationPropertyChangedEventHandler_Vtbl =
        IUIAutomationPropertyChangedEventHandler_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: Self::query_interface,
                AddRef: Self::add_ref,
                Release: Self::release,
            },
            HandlePropertyChangedEvent: Self::changed,
        };

    fn create(shared: Weak<Shared>) -> IUIAutomationPropertyChangedEventHandler {
        let object = Box::new(Self {
            vtable: &Self::VTABLE,
            references: AtomicU32::new(1),
            shared,
        });
        // repr(C) puts the interface vtable pointer first. Transfer the initial
        // owned reference to the generated interface wrapper, which uses only
        // our IUnknown entries; the buggy generated callback thunk is not used.
        unsafe { IUIAutomationPropertyChangedEventHandler::from_raw(Box::into_raw(object).cast()) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        output: *mut *mut c_void,
    ) -> HRESULT {
        if output.is_null() {
            return E_POINTER;
        }
        unsafe { *output = std::ptr::null_mut() };
        if iid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *iid };
        if iid == IUnknown::IID
            || iid == IUIAutomationPropertyChangedEventHandler::IID
            || iid == IAgileObject::IID
        {
            // The state is immutable except for thread-safe atomics/Weak. The
            // callback borrows neither its sender nor native source-thread data.
            unsafe {
                Self::add_ref(this);
                *output = this;
            }
            return S_OK;
        }
        if iid == windows::core::imp::IMarshal::IID {
            // Preserve the implement macro's free-threaded marshaling behavior.
            // This helper owns a separate outer reference and delegates to the
            // system marshaler; it never sees a property VARIANT.
            unsafe {
                Self::add_ref(this);
                return windows::core::imp::marshaler(IUnknown::from_raw(this), output);
            }
        }
        E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let object = unsafe { &*this.cast::<Self>() };
        let previous = object.references.fetch_add(1, Ordering::Relaxed);
        if previous >= i32::MAX as u32 {
            std::process::abort();
        }
        previous + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let remaining = unsafe { &*this.cast::<Self>() }
            .references
            .fetch_sub(1, Ordering::Release)
            - 1;
        if remaining == 0 {
            fence(Ordering::Acquire);
            unsafe { drop(Box::from_raw(this.cast::<Self>())) };
        }
        remaining
    }

    unsafe extern "system" fn changed(
        this: *mut c_void,
        _: *mut c_void,
        _: UIA_PROPERTY_ID,
        value: VARIANT,
    ) -> HRESULT {
        let _borrowed_value = ManuallyDrop::new(value);
        let object = unsafe { &*this.cast::<Self>() };
        if let Some(shared) = object.shared.upgrade() {
            let _ = shared.wake();
        }
        S_OK
    }
}

struct TaskbarLayout {
    bar: HWND,
    automation: IUIAutomation,
    root: IUIAutomationElement,
    handler: IUIAutomationPropertyChangedEventHandler,
    expected: String,
}

impl TaskbarLayout {
    fn new(app_id: &str, shared: &Arc<Shared>) -> Result<Self> {
        unsafe {
            let bar = FindWindowW(w!("Shell_TrayWnd"), None)?;
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            let root = automation.ElementFromHandle(bar)?;
            let expected = if app_id.starts_with("Appid: ") {
                app_id.to_owned()
            } else {
                format!("Appid: {app_id}")
            };
            let handler = TaskbarLayoutChanged::create(Arc::downgrade(shared));
            // Subscribe before querying; a static APP still needs an event when
            // Explorer completes its internal layout after WM_DPICHANGED.
            automation.AddPropertyChangedEventHandlerNativeArray(
                &root,
                TreeScope_Subtree,
                None,
                &handler,
                &[UIA_BoundingRectanglePropertyId, UIA_IsOffscreenPropertyId],
            )?;
            Ok(Self {
                bar,
                automation,
                root,
                handler,
                expected,
            })
        }
    }

    fn button(&self) -> Result<(RECT, bool, serde_json::Value)> {
        unsafe {
            let value = VARIANT::from(BSTR::from(&self.expected));
            let condition = self
                .automation
                .CreatePropertyCondition(UIA_AutomationIdPropertyId, &value)?;
            let button = self
                .root
                .FindFirst(TreeScope_Descendants, &condition)
                .context("taskbar AutomationId was not found")?;
            let bounds = button.CurrentBoundingRectangle()?;
            let center = POINT {
                x: bounds.left + (bounds.right - bounds.left) / 2,
                y: bounds.top + (bounds.bottom - bounds.top) / 2,
            };
            let mut matched = false;
            let mut hit = Vec::new();
            if bounds.right > bounds.left
                && bounds.bottom > bounds.top
                && !button.CurrentIsOffscreen()?.as_bool()
            {
                let walker = self.automation.RawViewWalker()?;
                let mut current = self.automation.ElementFromPoint(center);
                // DPI changes can expose new taskbar origin + old button-local
                // geometry. UIA promises physical coordinates; do not rescale them.
                // Confirm the actual hit belongs to this precise button incarnation.
                while let Ok(element) = current {
                    if hit.len() >= 24 {
                        break;
                    }
                    hit.push(
                        json!({"id":element.CurrentAutomationId().ok().map(|s|s.to_string()),
                    "class":element.CurrentClassName().ok().map(|s|s.to_string()),
                    "name":element.CurrentName().ok().map(|s|s.to_string())}),
                    );
                    if self
                        .automation
                        .CompareElements(&button, &element)?
                        .as_bool()
                    {
                        matched = element.CurrentAutomationId()? == self.expected.as_str();
                        break;
                    }
                    if self
                        .automation
                        .CompareElements(&self.root, &element)?
                        .as_bool()
                    {
                        break;
                    }
                    current = walker.GetParentElement(&element);
                }
            }
            let after = button.CurrentBoundingRectangle()?;
            matched &= array(after) == array(bounds);
            Ok((
                bounds,
                matched,
                json!({"event":"taskbar_anchor", "button":array(bounds),
                    "after":array(after),"center":[center.x,center.y], "valid":matched, "hit":hit}),
            ))
        }
    }
}

impl Drop for TaskbarLayout {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .automation
                .RemovePropertyChangedEventHandler(&self.root, &self.handler);
        }
    }
}

fn uia_diagnostic(hwnd: HWND, button: RECT) -> Result<serde_json::Value> {
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        let walker = automation.RawViewWalker()?;
        fn describe(element: &IUIAutomationElement) -> serde_json::Value {
            unsafe {
                json!({
                    "name":element.CurrentName().ok().map(|s|s.to_string()),
                    "class":element.CurrentClassName().ok().map(|s|s.to_string()),
                    "id":element.CurrentAutomationId().ok().map(|s|s.to_string()),
                    "rect":element.CurrentBoundingRectangle().ok().map(array),
                    "hwnd":element.CurrentNativeWindowHandle().ok().map(|h|h.0 as usize),
                    "offscreen":element.CurrentIsOffscreen().ok().map(|v|v.as_bool())
                })
            }
        }
        let point = POINT {
            x: (button.left + button.right) / 2,
            y: button.top - 32,
        };
        let mut ancestors = Vec::new();
        let mut current = automation.ElementFromPoint(point);
        while let Ok(element) = current {
            if ancestors.len() == 20 {
                break;
            }
            ancestors.push(describe(&element));
            current = walker.GetParentElement(&element);
        }
        let mut descendants = Vec::new();
        let mut pending = VecDeque::new();
        if let Ok(root) = automation.ElementFromHandle(hwnd) {
            pending.push_back((root, 0));
        }
        while let Some((element, depth)) = pending.pop_front() {
            if descendants.len() == 128 {
                break;
            }
            let mut row = describe(&element);
            row["depth"] = json!(depth);
            descendants.push(row);
            if depth < 10 {
                let mut child = walker.GetFirstChildElement(&element);
                while let Ok(element) = child {
                    if pending.len() == 128 {
                        break;
                    }
                    pending.push_back((element.clone(), depth + 1));
                    child = walker.GetNextSiblingElement(&element);
                }
            }
        }
        Ok(
            json!({"event":"xaml_uia","hwnd":hwnd.0 as usize,"point":[point.x,point.y],"ancestors":ancestors,"descendants":descendants}),
        )
    }
}

fn inject(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    ensure!(
        sent == inputs.len() as u32,
        "SendInput accepted {sent}/{} events",
        inputs.len()
    );
    Ok(())
}
fn move_to(x: i32, y: i32) -> Result<()> {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    ensure!(
        width > 1 && height > 1 && x >= left && y >= top && x < left + width && y < top + height,
        "point outside virtual screen"
    );
    inject(&[INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ((i64::from(x - left) * 65535) / i64::from(width - 1)) as i32,
                dy: ((i64::from(y - top) * 65535) / i64::from(height - 1)) as i32,
                dwFlags: MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | MOUSEEVENTF_MOVE_NOCOALESCE,
                ..Default::default()
            },
        },
    }])
}
fn button(down: bool) -> Result<()> {
    inject(&[INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: if down {
                    MOUSEEVENTF_LEFTDOWN
                } else {
                    MOUSEEVENTF_LEFTUP
                },
                ..Default::default()
            },
        },
    }])
}
fn escape() -> Result<()> {
    inject(&[
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ])
}

struct State {
    display_session: Option<crate::remote_display::Session>,
    display_lost: bool,
    app: Option<AppWindow>,
    initial_dpi: u32,
    requested_dpi: u32,
    options: Options,
    log: std::fs::File,
    publish: tokio::sync::watch::Sender<Arc<Update>>,
    shared: Arc<Shared>,
    update: Update,
    open_pending: bool,
    taskbar_layout: Option<TaskbarLayout>,
    anchor_diagnostic: Option<serde_json::Value>,
    requested: bool,
    explorer: u32,
    panel: Option<HWND>,
    activation: Option<PanelActivationLease>,
    capture: Option<Capture>,
    monitor_rect: Option<RECT>,
    window_rect: Option<[i32; 4]>,
    frame_layout: Option<[u32; 2]>,
    generation: u64,
    pressed: bool,
    exit_point: Option<POINT>,
    button_rect: Option<RECT>,
    uia_diagnostics: BTreeSet<(usize, Option<[i32; 4]>)>,
    islands: BTreeSet<usize>,
    associated_islands: BTreeSet<usize>,
    island_validity: Option<serde_json::Value>,
    alpha_island: bool,
    alpha_diagnostic: bool,
    alpha_last_bounds: Option<[i32; 4]>,
    shutdown_complete: bool,
    restoration_complete: bool,
    dpi_restore_pending: bool,
}
impl State {
    fn release_hidden_activation(&mut self) -> Result<bool> {
        let Some(lease) = &mut self.activation else {
            return Ok(true);
        };
        match lease.lifetime()? {
            PanelLifetime::Visible => return Ok(false),
            PanelLifetime::Hidden => lease.close("native_hide")?,
            PanelLifetime::Gone => lease.destroyed(),
        }
        self.activation = None;
        Ok(true)
    }

    fn lease_activation(&mut self, hwnd: HWND) -> Result<()> {
        self.release_hidden_activation()?;
        if let Some(lease) = &self.activation {
            ensure!(
                lease.hwnd() == hwnd,
                "previous native preview is still visible"
            );
            return lease.validate();
        }
        self.activation = Some(PanelActivationLease::acquire(
            hwnd,
            self.explorer,
            self.log.try_clone()?,
        )?);
        Ok(())
    }

    fn record(&mut self, mut value: serde_json::Value) {
        value["timestamp_us"] = json!(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_micros())
        );
        let _ = writeln!(self.log, "{value}");
    }
    fn send(&mut self, message: impl Into<String>) {
        self.update.sequence += 1;
        self.update.foreground = unsafe { GetForegroundWindow() }.0 as u64;
        self.update.pointer_pressed = self.pressed;
        self.update.source_dpi = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
            .map(|bar| unsafe { GetDpiForWindow(bar) })
            .unwrap_or(96);
        self.update.message = self
            .update
            .unavailable
            .clone()
            .unwrap_or_else(|| message.into());
        self.publish.send_replace(Arc::new(self.update.clone()));
    }

    fn check_display_session(&mut self) {
        if self.display_lost {
            return;
        }
        let Some(Err(error)) = self
            .display_session
            .as_ref()
            .map(|session| session.validate())
        else {
            return;
        };
        let reason = format!(
            "Remote display session ended or became unavailable: {error:#}. Restart the remote session and source to reconnect."
        );
        self.display_lost = true;
        self.dpi_restore_pending = false;
        self.restoration_complete = false;
        let cleanup = self.restore_session("remote_display_lost");
        self.record(json!({"event":"remote_display_lost", "reason":reason,
            "cleanup_error":cleanup.as_ref().err().map(|error|format!("{error:#}"))}));
        if matches!(cleanup, Ok(true)) {
            // Stop WGC notifications after owned input/focus has been restored.
            self.app = None;
        }
        self.capture = None;
        self.update.unavailable = Some(reason.clone());
        self.update.app = None;
        self.update.surface = None;
        self.update.bgra.clear();
        self.update.width = 0;
        self.update.height = 0;
        self.update.capture_timestamp_100ns = 0;
        // The transport can now finish a terminal snapshot before it observes
        // input rejection. Never stop first and race away the last diagnostic.
        self.send(reason);
        let mut pending = self.shared.pending.lock().unwrap();
        self.shared.stop();
        *pending = Pending::default();
        let _ = self.log.flush();
    }
    fn release_button(&mut self) -> Result<()> {
        if self.pressed {
            // Keep the ownership bit on failure so later cancellation/event
            // processing retries the release instead of silently forgetting it.
            // Abort over a neutral screen point, never over the last hovered
            // close button: releasing there would complete an unintended click.
            let exit = self.exit_point.context("no safe pointer release point")?;
            if let Err(error) = move_to(exit.x, exit.y) {
                self.record(json!({"event":"release_pending","error":format!("{error:#}")}));
                return Err(error);
            }
            if let Err(error) = button(false) {
                self.record(json!({"event":"release_pending","error":format!("{error:#}")}));
                return Err(error);
            }
            self.pressed = false;
        }
        Ok(())
    }
    fn retire(&mut self) -> Result<()> {
        let release = self.release_button();
        if let Some(app) = &mut self.app {
            app.retire_preview_focus();
        }
        self.capture = None;
        self.panel = None;
        self.monitor_rect = None;
        self.window_rect = None;
        self.frame_layout = None;
        self.alpha_island = false;
        self.alpha_diagnostic = false;
        self.alpha_last_bounds = None;
        self.update.surface = None;
        self.update.bgra.clear();
        self.update.width = 0;
        self.update.height = 0;
        release
    }
    fn cancel(&mut self) -> Result<()> {
        self.open_pending = false;
        self.taskbar_layout = None;
        self.requested = false;
        let mut failure = None;
        if let Err(error) = self.release_button() {
            failure = Some(error);
        }
        // Hover flyouts usually are not foreground. Escape must never be sent
        // to the unrelated APP that remains foreground underneath that flyout.
        let foreground = unsafe { GetForegroundWindow() };
        if self.panel.is_some_and(|h| unsafe {
            IsWindow(Some(h)).as_bool()
                && IsWindowVisible(h).as_bool()
                && (foreground == h || IsChild(h, foreground).as_bool())
        }) && let Err(error) = escape()
        {
            failure = Some(error);
        }
        if let Some(point) = self.exit_point
            && let Err(error) = move_to(point.x, point.y)
        {
            failure = Some(error);
        }
        if let Err(error) = self.retire() {
            failure = Some(error);
        }
        if !self.pressed {
            self.exit_point = None;
        }
        self.send(if self.pressed {
            "Preview cancelled; mouse release remains pending"
        } else {
            "Preview cancelled; owned buttons released"
        });
        self.record(json!({"event":"cancel","pressed":self.pressed,"error":failure.as_ref().map(ToString::to_string)}));
        failure.map_or(Ok(()), Err)
    }

    fn cancel_input(&mut self) -> Result<()> {
        // Attempt both independent releases even when one of them fails.
        let preview = self.cancel();
        let app = self.app.as_mut().map_or(Ok(()), AppWindow::cancel_pointer);
        preview.and(app)
    }
    fn open(&mut self) -> Result<()> {
        if self.open_pending || self.requested || self.pressed {
            self.cancel()?;
        }
        self.taskbar_layout = Some(TaskbarLayout::new(&self.options.app_id, &self.shared)?);
        self.open_pending = true;
        self.anchor_diagnostic = None;
        self.send("Waiting for taskbar button layout");
        self.try_open()
    }

    fn try_open(&mut self) -> Result<()> {
        if !self.open_pending {
            return Ok(());
        }
        let layout = self
            .taskbar_layout
            .as_ref()
            .context("missing taskbar layout observer")?;
        let bar = layout.bar;
        let actual_dpi = unsafe { GetDpiForWindow(bar) };
        if self.options.remote_display
            && !self.options.external_app
            && actual_dpi != self.requested_dpi
        {
            // Configure and Open can arrive in the same network batch. The old
            // button geometry may still hit correctly before Windows applies
            // the accepted DPI request; that must not complete this Open.
            let diagnostic = json!({"event":"taskbar_anchor", "valid":false,
                "reason":"shell_dpi_pending", "actual_dpi":actual_dpi,
                "requested_dpi":self.requested_dpi});
            if self.anchor_diagnostic.as_ref() != Some(&diagnostic) {
                self.record(diagnostic.clone());
                self.anchor_diagnostic = Some(diagnostic);
            }
            return Ok(());
        }
        let (bounds, valid, diagnostic) = layout.button()?;
        if self.anchor_diagnostic.as_ref() != Some(&diagnostic) {
            self.record(diagnostic.clone());
            self.anchor_diagnostic = Some(diagnostic);
        }
        if !valid {
            return Ok(());
        }
        self.open_pending = false;
        self.taskbar_layout = None;
        self.button_rect = Some(bounds);
        self.uia_diagnostics.clear();
        self.island_validity = None;
        self.explorer = pid(bar);
        // A rapid close/open can keep the same Shell island visible throughout
        // its native hide delay. Keep only previously alpha-validated handles
        // for this fixed AppID; the new capture still receives a new generation.
        self.islands = self
            .associated_islands
            .iter()
            .copied()
            .filter(|raw| {
                let hwnd = HWND(*raw as *mut _);
                pid(hwnd) == self.explorer
                    && class_name(hwnd) == "XamlExplorerHostIslandWindow"
                    && unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() }
            })
            .collect();
        let monitor = unsafe { MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() },
            "monitor bounds unavailable"
        );
        self.exit_point = Some(POINT {
            x: info.rcWork.left + 3,
            y: info.rcWork.top + 3,
        });
        self.requested = true;
        let exit = self.exit_point.unwrap();
        move_to(exit.x, exit.y)?;
        move_to(
            (bounds.left + bounds.right) / 2,
            (bounds.top + bounds.bottom) / 2,
        )?;
        self.record(json!({"event":"open","app_id":self.options.app_id,"taskbar":bar.0 as usize,"pid":self.explorer,"button":array(bounds)}));
        self.send("Waiting for Explorer thumbnail preview");
        // An already-visible island need not raise another SHOW event.
        self.shared.wake()?;
        Ok(())
    }
    fn reconcile(&mut self, invalidated: &BTreeSet<usize>, invalidate_all: bool) -> Result<()> {
        if self
            .panel
            .is_some_and(|h| invalidate_all || invalidated.contains(&(h.0 as usize)))
        {
            self.retire()?;
            self.send("Shell preview lifetime ended");
        }
        if !self.requested {
            return Ok(());
        }
        if self.panel.is_none() {
            self.release_button()?;
        }
        let candidates: Vec<_> = self.islands.iter().map(|raw| {
            let hwnd = HWND(*raw as *mut _);
            json!({"hwnd":raw,"exists":unsafe{IsWindow(Some(hwnd)).as_bool()},"visible":unsafe{IsWindowVisible(hwnd).as_bool()},"pid":pid(hwnd),"class":class_name(hwnd),"rect":rect(hwnd).ok().map(array)})
        }).collect();
        let validity = json!(candidates);
        if self.island_validity.as_ref() != Some(&validity) {
            self.record(
                json!({"event":"island_candidates","explorer":self.explorer,"candidates":validity}),
            );
            self.island_validity = Some(validity);
        }
        let found = find_panel(self.explorer, &self.islands)?;
        if found.is_none() {
            if self.panel.is_some() {
                self.retire()?;
                self.send("Shell preview hidden");
            }
            return Ok(());
        }
        let hwnd = found.unwrap();
        let bounds = rect(hwnd)?;
        let native = array(native_rect(hwnd)?);
        if self.panel == Some(hwnd)
            && self.window_rect == Some(native)
            && (self.alpha_island
                || self
                    .update
                    .surface
                    .as_ref()
                    .is_some_and(|s| s.rect == array(bounds)))
        {
            return Ok(());
        }
        self.retire()?;
        self.generation += 1;
        self.alpha_island = class_name(hwnd) == "XamlExplorerHostIslandWindow";
        let target = if self.options.monitor && !self.alpha_island {
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() },
                "capture monitor disappeared"
            );
            self.monitor_rect = Some(info.rcMonitor);
            Target::Monitor(monitor)
        } else {
            Target::Window(hwnd)
        };
        let weak = Arc::downgrade(&self.shared);
        self.capture = Some(Capture::start(
            target,
            anyremote_windows_capture::Options {
                allow_software: true,
                ..Default::default()
            },
            move || {
                if let Some(shared) = weak.upgrade() {
                    let _ = shared.wake();
                }
            },
        )?);
        self.panel = Some(hwnd);
        self.window_rect = Some(native);
        if self.alpha_island {
            self.record(json!({"event":"island_tentative","hwnd":hwnd.0 as usize,"native_rect":native,"generation":self.generation}));
            self.send("Inspecting XAML preview transparency; no desktop surface published");
            return Ok(());
        }
        self.lease_activation(hwnd)?;
        self.update.surface = Some(Surface {
            generation: self.generation,
            hwnd: hwnd.0 as u64,
            rect: array(bounds),
            class_name: class_name(hwnd),
            capture_mode: if self.options.monitor {
                "monitor-crop"
            } else {
                "window"
            }
            .into(),
        });
        self.record(json!({"event":"panel","surface":self.update.surface,"window_rect":native}));
        self.send("Shell preview opened; waiting for pixels");
        Ok(())
    }
    fn input(&mut self, command: Command) -> Result<()> {
        validate_app_command(self.options.external_app, &command)?;
        self.restoration_complete = false;
        let (generation, x, y, transition) = match command {
            Command::Configure { dpi } => {
                ensure!((96..=480).contains(&dpi), "DPI must be 96..480");
                if self.requested_dpi == dpi {
                    if let Some(app) = &mut self.app {
                        app.set_dpi_request(dpi, None);
                    }
                    return Ok(());
                }
                self.cancel()?;
                let result = if self.options.remote_display {
                    crate::remote_display::request_dpi(dpi).map(|_| ())
                } else {
                    Err(anyhow::anyhow!(
                        "source is not attached to a remote display"
                    ))
                };
                if let Some(app) = &mut self.app {
                    app.set_dpi_request(dpi, result.as_ref().err().map(ToString::to_string));
                }
                if result.is_ok() {
                    self.requested_dpi = dpi;
                }
                self.record(json!({"event":"dpi_request","dpi":dpi,"accepted":result.is_ok(),"error":result.as_ref().err().map(ToString::to_string)}));
                result?;
                return Ok(());
            }
            Command::WindowFocus { active, request } => {
                self.cancel()?;
                let result = self
                    .app
                    .as_mut()
                    .context("no bound APP")?
                    .focus(active, request);
                self.record(json!({"event":"window_focus_request","active":active,"request":request,"error":result.as_ref().err().map(ToString::to_string)}));
                return result;
            }
            Command::WindowPointer {
                generation,
                x,
                y,
                down,
            } => {
                return self
                    .app
                    .as_mut()
                    .context("no bound APP")?
                    .pointer(generation, x, y, down);
            }
            Command::Open => return self.open(),
            Command::Blur => return self.cancel_input(),
            Command::Barrier { request } => {
                // This runs on the same FIFO/native input thread as Blur and
                // button UP. Never acknowledge from the network enqueue path.
                acknowledge_input(&mut self.update, request)?;
                self.record(
                    json!({"event":"input_barrier","request":request,"pressed":self.pressed}),
                );
                self.send("Prior input commands processed");
                return Ok(());
            }
            Command::Move { generation, x, y } => (generation, x, y, None),
            Command::Button {
                generation,
                x,
                y,
                down,
            } => (generation, x, y, Some(down)),
        };
        let surface = self
            .update
            .surface
            .as_ref()
            .context("preview is not visible")?;
        ensure!(generation == surface.generation, "stale preview generation");
        let hwnd = self.panel.context("preview closed")?;
        let mut panel_pid = 0;
        let panel_thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut panel_pid)) };
        ensure!(
            panel_pid == self.explorer
                && panel_thread != 0
                && unsafe { IsWindowVisible(hwnd).as_bool() },
            "preview identity changed"
        );
        ensure!(
            (self.alpha_island || array(rect(hwnd)?) == surface.rect)
                && Some(array(native_rect(hwnd)?)) == self.window_rect,
            "preview moved before input"
        );
        ensure!(self.update.width > 0, "preview has no current frame");
        self.activation
            .as_ref()
            .context("preview activation lease unavailable")?
            .validate()?;
        let inside =
            x >= 0 && y >= 0 && x < self.update.width as i32 && y < self.update.height as i32;
        // A captured drag retains screen-coordinate semantics outside the
        // panel. In particular, move away before releasing a close-button
        // press, so an aborted gesture cannot become a click at the old point.
        ensure!(
            inside || (self.pressed && transition != Some(true)),
            "input outside current preview frame"
        );
        if self.alpha_island && transition == Some(true) {
            let offset = (y as usize * self.update.width as usize + x as usize) * 4 + 3;
            ensure!(
                self.update.bgra.get(offset).copied().unwrap_or(0) != 0,
                "transparent preview pixel cannot start a pointer gesture"
            );
        }
        let point = POINT {
            x: surface.rect[0]
                .checked_add(x)
                .context("pointer x overflow")?,
            y: surface.rect[1]
                .checked_add(y)
                .context("pointer y overflow")?,
        };
        if inside && !self.pressed {
            let hit = unsafe { WindowFromPoint(point) };
            ensure!(
                hit == hwnd || unsafe { IsChild(hwnd, hit).as_bool() },
                "preview is obscured at input point"
            );
        }
        move_to(point.x, point.y)?;
        if let Some(down) = transition {
            if down {
                ensure!(
                    !self.pressed && unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0,
                    "another pointer press is active"
                );
            } else {
                ensure!(self.pressed, "no owned pointer press");
            }
            button(down)?;
            self.pressed = down;
            if down && let Some(app) = &mut self.app {
                app.begin_preview_focus(hwnd, panel_thread, panel_pid);
            }
            self.record(
                json!({"event":"pointer_button","generation":generation,"x":x,"y":y,"down":down,
                    "hwnd":hwnd.0 as u64,"pid":panel_pid,"thread":panel_thread}),
            );
            self.send(if down {
                "Pointer button pressed"
            } else {
                "Pointer button released"
            });
        }
        Ok(())
    }
    /// Restore all resources owned by this connection. An accepted display
    /// request remains pending until Explorer reports the original actual DPI.
    /// The activation lease also waits for the native preview to hide. `false`
    /// waits for an existing native wake; it never repeats the IOCTL.
    fn restore_session(&mut self, reason: &str) -> Result<bool> {
        if self.restoration_complete {
            return Ok(true);
        }
        let preview = if self.open_pending
            || self.requested
            || self.pressed
            || self.panel.is_some()
            || self.capture.is_some()
            || self.exit_point.is_some()
        {
            self.cancel()
        } else {
            Ok(())
        };
        let activation = self.release_hidden_activation();
        let app = self.app.as_mut().map_or(Ok(()), AppWindow::restore);
        // Attempt every independent cleanup even if releasing one input fails.
        let dpi = if self.options.remote_display
            && !self.options.external_app
            && !self.display_lost
            && self.requested_dpi != self.initial_dpi
        {
            match crate::remote_display::request_dpi(self.initial_dpi) {
                Ok(_) => {
                    self.requested_dpi = self.initial_dpi;
                    self.dpi_restore_pending = true;
                    if let Some(app) = &mut self.app {
                        app.set_dpi_request(self.initial_dpi, None);
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        let actual_dpi = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
            .ok()
            .map(|bar| unsafe { GetDpiForWindow(bar) });
        if self.dpi_restore_pending && actual_dpi == Some(self.initial_dpi) {
            self.dpi_restore_pending = false;
        }
        let errors: Vec<String> = [
            ("preview", preview.as_ref().err()),
            ("app", app.as_ref().err()),
            ("dpi", dpi.as_ref().err()),
            ("activation", activation.as_ref().err()),
        ]
        .into_iter()
        .filter_map(|(stage, error)| error.map(|error| format!("{stage}: {error:#}")))
        .collect();
        self.restoration_complete = errors.is_empty()
            && !self.pressed
            && !self.dpi_restore_pending
            && matches!(activation, Ok(true));
        self.record(json!({
            "event":"session_restore", "reason":reason,
            "preview_restored":preview.is_ok() && !self.pressed,
            "app_restored":app.is_ok(), "dpi_request_restored":dpi.is_ok() && !self.display_lost,
            "remote_display_lost":self.display_lost,
            "dpi_restore_skipped":self.display_lost || self.options.external_app,
            "dpi_owned":!self.options.external_app,
            "dpi_pending":self.dpi_restore_pending, "actual_dpi":actual_dpi,
            "activation_pending":self.activation.is_some(),
            "initial_dpi":self.initial_dpi, "complete":self.restoration_complete,
            "errors":errors,
        }));
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        ensure!(!self.pressed, "preview mouse release remains pending");
        Ok(self.restoration_complete)
    }

    fn finish_shutdown(&mut self) -> Result<bool> {
        if !self.restore_session("shutdown")? {
            return Ok(false);
        }
        writeln!(
            self.log,
            "{}",
            json!({
                "event":"shutdown_complete", "pressed":false,
                "app_restored":true, "dpi_restored":!self.display_lost,
                "remote_display_lost":self.display_lost,
            })
        )?;
        self.log.flush()?;
        self.shutdown_complete = true;
        Ok(true)
    }

    /// `Some(false)` waits for DPI application or native preview hide; `None` means an error
    /// needs another explicit stop signal rather than an automatic retry loop.
    fn shutdown_step(&mut self) -> Option<bool> {
        match self.finish_shutdown() {
            Ok(true) => Some(true),
            Ok(false) => {
                self.record(
                    json!({"event":"shutdown_pending","dpi_pending":self.dpi_restore_pending,
                        "activation_pending":self.activation.is_some()}),
                );
                let _ = self.log.flush();
                Some(false)
            }
            Err(error) => {
                self.record(json!({"event":"shutdown_incomplete","pressed":self.pressed,"error":format!("{error:#}")}));
                let _ = self.log.flush();
                self.send("Shutdown incomplete; signal the stop event again to retry");
                None
            }
        }
    }

    fn frame(&mut self) -> Result<()> {
        let Some(capture) = &mut self.capture else {
            return Ok(());
        };
        let Some(frame) = capture.try_frame()? else {
            return Ok(());
        };
        let [width, height] = frame.size();
        ensure!(
            width > 0
                && height > 0
                && u64::from(width) * u64::from(height) * 4 <= 128 * 1024 * 1024,
            "capture exceeds diagnostic bound"
        );
        let pixels = frame.read_bgra()?;
        if self.alpha_island {
            let native = self.window_rect.context("missing island bounds")?;
            ensure!(
                [width, height]
                    == [
                        (native[2] - native[0]) as u32,
                        (native[3] - native[1]) as u32
                    ],
                "XAML capture size differs from measured island bounds"
            );
            let mut extent = [width as i32, height as i32, 0, 0];
            let mut nonzero = 0u64;
            let mut opaque = 0u64;
            for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                if pixel[3] != 0 {
                    let x = (index % width as usize) as i32;
                    let y = (index / width as usize) as i32;
                    extent[0] = extent[0].min(x);
                    extent[1] = extent[1].min(y);
                    extent[2] = extent[2].max(x + 1);
                    extent[3] = extent[3].max(y + 1);
                    nonzero += 1;
                    opaque += u64::from(pixel[3] == 255);
                }
            }
            let alpha = (nonzero > 0).then_some(extent);
            if !self.alpha_diagnostic || alpha != self.alpha_last_bounds {
                self.record(json!({"event":"island_alpha","generation":self.generation,"size":[width,height],"nonzero":nonzero,"opaque":opaque,"total":u64::from(width)*u64::from(height),"bounds":alpha}));
                self.alpha_last_bounds = alpha;
            }
            if self.options.diagnostics && !self.alpha_diagnostic {
                let path = self
                    .options
                    .log
                    .with_file_name(format!("island-first-{}.bmp", self.generation));
                save_bgra(&path, width, height, &pixels)?;
                self.record(json!({"event":"island_diagnostic_saved","path":path}));
            }
            self.alpha_diagnostic = true;
            let valid = alpha.filter(|r| {
                nonzero < u64::from(width) * u64::from(height)
                    && near_button(
                        RECT {
                            left: native[0] + r[0],
                            top: native[1] + r[1],
                            right: native[0] + r[2],
                            bottom: native[1] + r[3],
                        },
                        self.button_rect.unwrap(),
                    )
            });
            let Some(bounds) = valid else {
                if self.update.surface.is_some() {
                    self.release_button()?;
                    self.update.surface = None;
                    self.update.bgra.clear();
                    self.update.width = 0;
                    self.update.height = 0;
                    self.send("XAML transparency no longer identifies a bounded preview");
                }
                return Ok(());
            };
            let screen = [
                native[0] + bounds[0],
                native[1] + bounds[1],
                native[0] + bounds[2],
                native[1] + bounds[3],
            ];
            self.lease_activation(self.panel.context("validated preview has no HWND")?)?;
            self.associated_islands
                .insert(self.panel.unwrap().0 as usize);
            if self
                .update
                .surface
                .as_ref()
                .is_none_or(|s| s.rect != screen)
            {
                self.release_button()?;
                self.generation += 1;
                self.update.surface = Some(Surface {
                    generation: self.generation,
                    hwnd: self.panel.unwrap().0 as u64,
                    rect: screen,
                    class_name: "XamlExplorerHostIslandWindow".into(),
                    capture_mode: "window-alpha-crop".into(),
                });
                self.record(json!({"event":"island_alpha_bound","surface":self.update.surface}));
            }
        }
        let surface = self
            .update
            .surface
            .as_ref()
            .context("no validated preview bounds")?
            .clone();
        if self.frame_layout != Some([width, height]) {
            self.record(json!({"event":"frame_layout","size":[width,height],"surface":surface,"window_rect":self.window_rect,"monitor_rect":self.monitor_rect.map(array)}));
            self.frame_layout = Some([width, height]);
        }
        let desired = [
            (surface.rect[2] - surface.rect[0]) as u32,
            (surface.rect[3] - surface.rect[1]) as u32,
        ];
        let offset = if let Some(monitor) = self.monitor_rect {
            [
                surface.rect[0] - monitor.left,
                surface.rect[1] - monitor.top,
            ]
        } else if [width, height] == desired {
            [0, 0]
        } else {
            // Capture uses either DWM bounds (our published coordinates) or the
            // measured native window rectangle. Crop the latter's border; do
            // not stretch pixels or infer offsets from an unexplained size.
            let native = self.window_rect.unwrap();
            if [width, height]
                != [
                    (native[2] - native[0]) as u32,
                    (native[3] - native[1]) as u32,
                ]
            {
                return Ok(());
            }
            [surface.rect[0] - native[0], surface.rect[1] - native[1]]
        };
        if offset[0] < 0
            || offset[1] < 0
            || offset[0] as u32 + desired[0] > width
            || offset[1] as u32 + desired[1] > height
        {
            return Ok(());
        }
        let mut cropped = Vec::with_capacity(desired[0] as usize * desired[1] as usize * 4);
        for y in 0..desired[1] as usize {
            let start = ((offset[1] as usize + y) * width as usize + offset[0] as usize) * 4;
            cropped.extend_from_slice(&pixels[start..start + desired[0] as usize * 4]);
        }
        self.update.width = desired[0];
        self.update.height = desired[1];
        self.update.bgra = cropped;
        self.update.capture_timestamp_100ns = frame.timestamp_100ns();
        self.send("Streaming Explorer preview pixels");
        Ok(())
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.shared.stop();
        if !self.shutdown_complete && !self.restoration_complete {
            // Unwinding/error cleanup is best effort, not acknowledged shutdown.
            let result = self.restore_session("drop");
            if !matches!(result, Ok(true)) {
                self.record(json!({"event":"drop_cleanup_incomplete","pressed":self.pressed,"dpi_pending":self.dpi_restore_pending,"error":result.err().map(|error|format!("{error:#}"))}));
            }
            let _ = self.log.flush();
        }
    }
}

pub fn run(
    options: Options,
    publish: tokio::sync::watch::Sender<Arc<Update>>,
    ready: impl FnOnce(Controller),
) -> Result<()> {
    ensure!(
        !options.external_app || (options.target_window != 0 && options.target_pid != 0),
        "external APP mode requires a bound HWND and PID"
    );
    let ui_access = process_ui_access()?;
    if std::env::var_os("ANYREMOTE_EXPECT_UIACCESS").is_some() {
        ensure!(
            ui_access,
            "VM launcher did not supply the required UIAccess token"
        );
    }
    let stop_event = StopEvent::create(&options.stop_event)?;
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let _apartment = Apartment;
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let thread = unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    let shared = Arc::new(Shared {
        thread,
        alive: AtomicBool::new(true),
        restoring: AtomicBool::new(false),
        connection_changed: tokio::sync::watch::channel(()).0,
        notified: AtomicBool::new(false),
        pending: Mutex::new(Pending::default()),
    });
    EVENTS.with_borrow_mut(|slot| *slot = Arc::downgrade(&shared));
    // Register before discovering the device. A removal during startup remains
    // queued, and a static APP does not need to repaint for loss detection.
    let _display_notifications = if options.remote_display {
        let weak = Arc::downgrade(&shared);
        Some(crate::remote_display::Notifications::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.pending.lock().unwrap().display_changed = true;
                let _ = shared.wake();
            }
        })?)
    } else {
        None
    };
    let display_session = options
        .remote_display
        .then(crate::remote_display::Session::current)
        .transpose()?;
    let mut hooks = Hooks(vec![]);
    for event in [
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_HIDE,
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_SYSTEM_FOREGROUND,
    ] {
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                None,
                Some(win_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        ensure!(!hook.0.is_null(), "WinEvent registration failed");
        hooks.0.push(hook);
    }
    if let Some(parent) = options.log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&options.log)?;
    let mut state = State {
        display_session,
        display_lost: false,
        app: None,
        initial_dpi: unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
            .map(|bar| unsafe { GetDpiForWindow(bar) })
            .unwrap_or(96),
        requested_dpi: 0,
        options,
        log,
        publish,
        shared: shared.clone(),
        update: Update::default(),
        open_pending: false,
        taskbar_layout: None,
        anchor_diagnostic: None,
        requested: false,
        explorer: 0,
        panel: None,
        activation: None,
        capture: None,
        monitor_rect: None,
        window_rect: None,
        frame_layout: None,
        generation: 0,
        pressed: false,
        exit_point: None,
        button_rect: None,
        uia_diagnostics: BTreeSet::new(),
        islands: BTreeSet::new(),
        associated_islands: BTreeSet::new(),
        island_validity: None,
        alpha_island: false,
        alpha_diagnostic: false,
        alpha_last_bounds: None,
        shutdown_complete: false,
        restoration_complete: true,
        dpi_restore_pending: false,
    };
    state.requested_dpi = state.initial_dpi;
    state.record(json!({"event":"source_identity", "ui_access":ui_access,
        "external_app":state.options.external_app}));
    if state.options.target_window != 0 {
        let weak = Arc::downgrade(&shared);
        state.app = Some(AppWindow::new(
            state.options.target_window,
            state.options.target_pid,
            if state.options.external_app {
                AppMode::External
            } else {
                AppMode::Captured
            },
            move || {
                if let Some(shared) = weak.upgrade() {
                    let _ = shared.wake();
                }
            },
        )?);
        state.update.app = state.app.as_mut().unwrap().poll()?;
    }
    state.send("Connected; open a taskbar preview");
    state.record(json!({"event":"stop_ready","name":state.options.stop_event}));
    ready(Controller(shared.clone()));
    let mut stopping = false;
    let mut shutdown_waiting = false;
    let mut detach_waiting = false;
    loop {
        // The stop signal shares this thread with input state and capture
        // teardown. No timer or cross-thread mutation is needed to release a
        // held pointer before allowing the process to exit.
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[stop_event.0]),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        ensure!(wait != WAIT_FAILED, "stop/message wait failed");
        if wait == WAIT_OBJECT_0 {
            // Reset before attempting cleanup. On failure a later SetEvent
            // retries without spinning on an already-signalled manual event.
            unsafe {
                ResetEvent(stop_event.0)?;
            }
            state.check_display_session();
            stopping = true;
            shared.stop();
            *shared.pending.lock().unwrap() = Pending::default();
            let result = state.shutdown_step();
            if result == Some(true) {
                break;
            }
            shutdown_waiting = result == Some(false);
            continue;
        }
        ensure!(
            wait.0 == WAIT_OBJECT_0.0 + 1,
            "unexpected stop/message wait result"
        );
        let mut message = MSG::default();
        // WinEvent callbacks can be dispatched while waiting and leave no
        // queued MSG. Peek keeps the stop event observable in that case.
        if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
            continue;
        }
        if message.message == WM_QUIT {
            unsafe {
                SetEvent(stop_event.0)?;
            }
            continue;
        }
        if message.message == WAKE {
            shared.notified.store(false, Ordering::Release);
        } else {
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        let pending = std::mem::take(&mut *shared.pending.lock().unwrap());
        // Queued WinEvents contain only a HWND and may describe an older
        // lifetime. The lease's identity and cookie decide whether it ended.
        if let Err(error) = state.release_hidden_activation() {
            state.record(json!({"event":"activation_cleanup_error","error":format!("{error:#}")}));
        }
        if pending.display_changed || pending.detached || !pending.commands.is_empty() {
            state.check_display_session();
        }
        if stopping {
            // DPI application is asynchronous. Existing native events finish
            // that wait; an actual cleanup failure needs another stop signal.
            if shutdown_waiting {
                let result = state.shutdown_step();
                if result == Some(true) {
                    break;
                }
                shutdown_waiting = result == Some(false);
            }
            continue;
        }
        if state.display_lost {
            // Preserve the terminal snapshot and the explicit stop-event path;
            // ordinary console frames and commands can never resume this lease.
            continue;
        }
        if pending.detached || detach_waiting {
            match state.restore_session("detach") {
                Ok(true) => {
                    detach_waiting = false;
                    // A new lease must see the restored focus acknowledgement,
                    // not the last frame from the previous controller.
                    if let Some(app) = &mut state.app {
                        match app.poll() {
                            Ok(Some(view)) => state.update.app = Some(view),
                            Ok(None) => {}
                            Err(error) => {
                                state.record(json!({"event":"detach_snapshot_error","error":format!("{error:#}")}));
                                // Cleanup completed, but a new controller must
                                // not inherit stale acknowledgements or pixels.
                                state.send("APP capture failed; restart the source");
                                continue;
                            }
                        }
                    }
                    state.send("Connection closed; APP and DPI restored");
                    shared.finish_restoration();
                    state.record(
                        json!({"event":"detach_complete","app_restored":true,"dpi_restored":true}),
                    );
                }
                Ok(false) => {
                    detach_waiting = true;
                }
                Err(error) => {
                    detach_waiting = false;
                    state.record(json!({"event":"detach_incomplete","error":format!("{error:#}")}));
                    state.send("Connection cleanup failed; reconnect or signal stop to retry");
                }
            }
            let _ = state.log.flush();
        } else if pending.cancel
            && let Err(error) = state.cancel_input()
        {
            state.record(json!({"event":"cancel_incomplete","error":format!("{error:#}")}));
        }
        if shared.restoring.load(Ordering::Acquire) {
            // Controller rejects new commands while this gate is set. Do not
            // let a new connection resume input before old resources recover.
            continue;
        }
        if let Err(error) = state.try_open() {
            state.open_pending = false;
            state.taskbar_layout = None;
            state.record(json!({"event":"open_rejected", "error":format!("{error:#}")}));
            state.send(format!("Taskbar preview unavailable: {error}"));
        }
        if state.requested {
            let xaml_events: BTreeSet<_> = pending.shown.union(&pending.located).copied().collect();
            for raw in pending.shown {
                let hwnd = HWND(raw as *mut _);
                if pid(hwnd) == state.explorer
                    && unsafe { IsWindowVisible(hwnd).as_bool() }
                    && unsafe { GetAncestor(hwnd, GA_ROOT) } == hwnd
                {
                    if class_name(hwnd) == "XamlExplorerHostIslandWindow" {
                        state.islands.insert(raw);
                    }
                    state.record(json!({"event":"explorer_show","hwnd":raw,"class":class_name(hwnd),"rect":rect(hwnd).ok().map(array),"window_rect":native_rect(hwnd).ok().map(array)}));
                }
            }
            for raw in pending.located {
                let hwnd = HWND(raw as *mut _);
                if pid(hwnd) == state.explorer
                    && class_name(hwnd).starts_with("Xaml")
                    && unsafe { IsWindowVisible(hwnd).as_bool() }
                {
                    state.record(json!({"event":"explorer_location","hwnd":raw,"class":class_name(hwnd),"rect":rect(hwnd).ok().map(array),"window_rect":native_rect(hwnd).ok().map(array)}));
                }
            }
            for raw in xaml_events {
                let hwnd = HWND(raw as *mut _);
                let native = native_rect(hwnd).ok().map(array);
                if state.options.diagnostics
                    && pid(hwnd) == state.explorer
                    && class_name(hwnd).starts_with("Xaml")
                    && unsafe { IsWindowVisible(hwnd).as_bool() }
                    && state.uia_diagnostics.len() < 32
                    && state.uia_diagnostics.insert((raw, native))
                    && let Some(button) = state.button_rect
                {
                    match uia_diagnostic(hwnd, button) {
                        Ok(value) => state.record(value),
                        Err(error) => state.record(json!({"event":"xaml_uia_error","hwnd":raw,"error":format!("{error:#}")})),
                    }
                }
            }
        }
        if let Err(error) = state.reconcile(&pending.invalidated, pending.invalidate_all) {
            state.record(json!({"event":"reconcile_error","error":format!("{error:#}")}));
            let _ = state.retire();
            state.send(format!("Preview unavailable: {error}"));
        }
        for command in pending.commands {
            if let Err(error) = state.input(command) {
                state.record(json!({"event":"input_rejected","error":format!("{error:#}")}));
                if state.pressed {
                    let _ = state.cancel();
                }
                state.send(format!("Input rejected: {error}"));
            }
        }
        if let Err(error) = state.frame() {
            state.record(json!({"event":"capture_error","error":format!("{error:#}")}));
            let _ = state.retire();
            state.send(format!("Capture unavailable: {error}"));
        }
        if let Some(app) = &mut state.app {
            match app.poll() {
                Ok(Some(view)) => {
                    state.record(json!({"event":"app_state","info":view.info,"size":[view.width,view.height]}));
                    state.update.app = Some(view);
                    let message = state.update.message.clone();
                    state.send(message);
                }
                Ok(None) => {}
                Err(error) => {
                    state.record(json!({"event":"app_error","error":format!("{error:#}")}))
                }
            }
        }
        let foreground = unsafe { GetForegroundWindow() }.0 as u64;
        let source_dpi = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
            .ok()
            .map(|bar| unsafe { GetDpiForWindow(bar) })
            .unwrap_or(96);
        // Explorer can finish applying DPI after the APP's last static frame.
        // Publish its event independently; do not wait for another APP repaint.
        if foreground != state.update.foreground || source_dpi != state.update.source_dpi {
            let message = state.update.message.clone();
            state.send(message);
        }
    }
    Ok(())
}

fn process_ui_access() -> Result<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("open source process token")?;
    let mut enabled = 0u32;
    let mut length = 0u32;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut enabled as *mut u32).cast()),
            size_of::<u32>() as u32,
            &mut length,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    result.context("read source UIAccess token")?;
    Ok(enabled != 0)
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use windows::Win32::System::{
        Ole::{SafeArrayCreateVector, SafeArrayGetElement, SafeArrayPutElement},
        Variant::{VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_ARRAY, VT_EMPTY, VT_R8, VariantClear},
    };

    #[test]
    fn external_app_rejects_media_owner_commands_but_keeps_focus_and_preview() {
        for command in [
            Command::Configure { dpi: 96 },
            Command::Configure { dpi: 192 },
            Command::WindowPointer {
                generation: 1,
                x: 0,
                y: 0,
                down: Some(true),
            },
            Command::WindowPointer {
                generation: 1,
                x: 0,
                y: 0,
                down: Some(false),
            },
        ] {
            assert!(validate_app_command(true, &command).is_err());
            assert!(validate_app_command(false, &command).is_ok());
        }
        for command in [
            Command::WindowFocus {
                active: true,
                request: 1,
            },
            Command::WindowFocus {
                active: false,
                request: 2,
            },
            Command::Open,
            Command::Blur,
            Command::Barrier { request: 1 },
            Command::Move {
                generation: 1,
                x: 0,
                y: 0,
            },
            Command::Button {
                generation: 1,
                x: 0,
                y: 0,
                down: true,
            },
            Command::Button {
                generation: 1,
                x: 0,
                y: 0,
                down: false,
            },
        ] {
            assert!(validate_app_command(true, &command).is_ok());
        }
    }

    fn queued_controller() -> Controller {
        Controller(Arc::new(Shared {
            thread: 0,
            alive: AtomicBool::new(true),
            restoring: AtomicBool::new(false),
            connection_changed: tokio::sync::watch::channel(()).0,
            // The production wake is already queued; tests inspect the actual
            // shared command queue without sending Windows input/messages.
            notified: AtomicBool::new(true),
            pending: Mutex::new(Pending::default()),
        }))
    }

    #[test]
    fn barrier_cannot_pass_prior_input_and_cancel_discards_unexecuted_fences() {
        let controller = queued_controller();
        controller.send(preview_button(false)).unwrap();
        controller.send(Command::Blur).unwrap();
        controller.send(Command::Barrier { request: 12 }).unwrap();
        let mut pending = controller.0.pending.lock().unwrap();
        assert!(matches!(
            pending.commands.pop_front(),
            Some(Command::Button { down: false, .. })
        ));
        assert!(matches!(pending.commands.pop_front(), Some(Command::Blur)));
        assert!(matches!(
            pending.commands.pop_front(),
            Some(Command::Barrier { request: 12 })
        ));
        drop(pending);

        controller.send(Command::Barrier { request: 13 }).unwrap();
        controller.disconnect();
        let pending = controller.0.pending.lock().unwrap();
        assert!(pending.commands.is_empty() && pending.cancel && pending.detached);
    }

    #[test]
    fn barrier_is_nonzero_monotonic_and_does_not_invent_a_button_release() {
        let mut update = Update {
            pointer_pressed: true,
            ..Default::default()
        };
        assert!(acknowledge_input(&mut update, 0).is_err());
        acknowledge_input(&mut update, 7).unwrap();
        assert_eq!(update.input_ack, 7);
        assert!(update.pointer_pressed);
        assert!(acknowledge_input(&mut update, 6).is_err());
        assert!(acknowledge_input(&mut update, 7).is_err());
        assert_eq!(update.input_ack, 7);
        update.pointer_pressed = false;
        acknowledge_input(&mut update, 8).unwrap();
        assert_eq!(update.input_ack, 8);
        assert!(!update.pointer_pressed);
    }

    #[test]
    fn property_callback_keeps_safearray_owned_by_its_caller() {
        let controller = queued_controller();
        let handler = TaskbarLayoutChanged::create(Arc::downgrade(&controller.0));
        unsafe {
            // This is the same owned VT_ARRAY | VT_R8 payload used by UIA's
            // BoundingRectangle event, not a scalar that hides ownership bugs.
            let array = SafeArrayCreateVector(VT_R8, 0, 4);
            assert!(!array.is_null());
            let mut value = VARIANT {
                Anonymous: VARIANT_0 {
                    Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                        vt: VT_ARRAY | VT_R8,
                        Anonymous: VARIANT_0_0_0 { parray: array },
                        ..Default::default()
                    }),
                },
            };
            let coordinates = [2586.0_f64, 2064.0, 88.0, 96.0];
            for (index, coordinate) in coordinates.iter().enumerate() {
                SafeArrayPutElement(array, &(index as i32), (coordinate as *const f64).cast())
                    .unwrap();
            }
            for _ in 0..64 {
                // The generated *caller* copies ABI bytes without transferring
                // ownership. Our raw callback must leave this array untouched.
                handler
                    .HandlePropertyChangedEvent(None, UIA_BoundingRectanglePropertyId, &value)
                    .unwrap();
                for (index, expected) in coordinates.iter().enumerate() {
                    let mut actual = 0.0_f64;
                    SafeArrayGetElement(array, &(index as i32), (&mut actual as *mut f64).cast())
                        .unwrap();
                    assert_eq!(actual, *expected);
                }
            }
            // A late callback after source state is gone is equally non-owning.
            drop(controller);
            handler
                .HandlePropertyChangedEvent(None, UIA_BoundingRectanglePropertyId, &value)
                .unwrap();
            let replacement = 144.0_f64;
            SafeArrayPutElement(array, &3, (&replacement as *const f64).cast()).unwrap();
            let mut actual = 0.0_f64;
            SafeArrayGetElement(array, &3, (&mut actual as *mut f64).cast()).unwrap();
            assert_eq!(actual, replacement);
            // The caller still owns and explicitly clears its one allocation.
            VariantClear(&mut value).unwrap();
            assert_eq!(value.Anonymous.Anonymous.vt, VT_EMPTY);
        }
    }

    #[test]
    fn property_callback_com_identity_and_last_release_preserve_weak_lifetime() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let _apartment = Apartment;
        let controller = queued_controller();
        let handler = TaskbarLayoutChanged::create(Arc::downgrade(&controller.0));
        assert_eq!(Arc::weak_count(&controller.0), 1);
        let clone = handler.clone();
        let identity: IUnknown = clone.cast().unwrap();
        let agile: IAgileObject = identity.cast().unwrap();
        let property: IUIAutomationPropertyChangedEventHandler = agile.cast().unwrap();
        let marshal: windows::core::imp::IMarshal = handler.cast().unwrap();
        let marshal_identity: IUnknown = marshal.cast().unwrap();
        assert_eq!(property.as_raw(), handler.as_raw());
        assert_eq!(marshal_identity.as_raw(), handler.as_raw());
        assert_eq!(identity.as_raw(), handler.as_raw());
        assert_eq!(agile.as_raw(), handler.as_raw());
        let mut rejected = handler.as_raw();
        let hr = unsafe {
            (handler.vtable().base__.QueryInterface)(
                handler.as_raw(),
                &GUID::from_u128(0xfeedfeed_feed_feed_feed_feedfeedfeed),
                &mut rejected,
            )
        };
        assert_eq!(hr, E_NOINTERFACE);
        assert!(rejected.is_null());
        drop((handler, clone, identity, agile, marshal, marshal_identity));
        assert_eq!(Arc::weak_count(&controller.0), 1);
        drop(property);
        assert_eq!(Arc::weak_count(&controller.0), 0);
    }

    fn preview_button(down: bool) -> Command {
        Command::Button {
            generation: 7,
            x: 120,
            y: 40,
            down,
        }
    }

    #[test]
    fn blur_keeps_completed_preview_click_and_following_focus_in_wire_order() {
        let controller = queued_controller();
        for command in [
            preview_button(true),
            preview_button(false),
            Command::Blur,
            Command::WindowFocus {
                active: false,
                request: 2,
            },
        ] {
            controller.send(command).unwrap();
        }
        let pending = std::mem::take(&mut *controller.0.pending.lock().unwrap());
        assert!(!pending.cancel);
        assert!(matches!(
            pending.commands.as_slices(),
            (
                [
                    Command::Button { down: true, .. },
                    Command::Button { down: false, .. },
                    Command::Blur,
                    Command::WindowFocus {
                        active: false,
                        request: 2
                    }
                ],
                []
            )
        ));
    }

    #[test]
    fn blur_cannot_erase_up_when_down_already_left_the_pending_queue() {
        let controller = queued_controller();
        controller.send(preview_button(true)).unwrap();
        let previous = std::mem::take(&mut *controller.0.pending.lock().unwrap());
        assert!(matches!(
            previous.commands.front(),
            Some(Command::Button { down: true, .. })
        ));
        controller.send(preview_button(false)).unwrap();
        controller.send(Command::Blur).unwrap();
        let pending = std::mem::take(&mut *controller.0.pending.lock().unwrap());
        assert!(!pending.cancel);
        assert!(matches!(
            pending.commands.as_slices(),
            ([Command::Button { down: false, .. }, Command::Blur], [])
        ));
    }

    #[test]
    fn blur_is_after_pending_app_down_and_before_any_new_gesture() {
        let controller = queued_controller();
        controller
            .send(Command::WindowPointer {
                generation: 4,
                x: 3,
                y: 5,
                down: Some(true),
            })
            .unwrap();
        controller.send(Command::Blur).unwrap();
        let pending = std::mem::take(&mut *controller.0.pending.lock().unwrap());
        // The old bug set cancel=true and kept DOWN: main-loop cancellation ran
        // first, then replayed DOWN with no matching UP. Blur now owns its exact
        // queue position and releases both kinds of pointer at that position.
        assert!(!pending.cancel);
        assert!(matches!(
            pending.commands.as_slices(),
            (
                [
                    Command::WindowPointer {
                        down: Some(true),
                        ..
                    },
                    Command::Blur
                ],
                []
            )
        ));
        assert!(controller.0.pending.lock().unwrap().commands.is_empty());
    }

    #[test]
    fn full_queue_blur_uses_emergency_cancel_without_retaining_any_input() {
        let controller = queued_controller();
        for _ in 0..MAX_COMMANDS {
            controller.send(preview_button(true)).unwrap();
        }
        assert!(
            controller
                .send(Command::Blur)
                .unwrap_err()
                .to_string()
                .contains("overflow")
        );
        let pending = controller.0.pending.lock().unwrap();
        assert!(pending.cancel && pending.commands.is_empty());
    }

    #[test]
    fn cleanup_gate_rejects_new_focus_instead_of_silently_losing_it() {
        let shared = Arc::new(Shared {
            thread: 0,
            alive: AtomicBool::new(true),
            restoring: AtomicBool::new(true),
            connection_changed: tokio::sync::watch::channel(()).0,
            notified: AtomicBool::new(false),
            pending: Mutex::new(Pending::default()),
        });
        let controller = Controller(shared.clone());
        let error = controller
            .send(Command::WindowFocus {
                active: true,
                request: 1,
            })
            .unwrap_err();
        assert!(error.to_string().contains("cleanup is incomplete"));
        assert!(shared.pending.lock().unwrap().commands.is_empty());
        assert!(!shared.notified.load(Ordering::Acquire));

        shared.finish_restoration();
        shared.stop();
        assert!(
            controller
                .send(Command::Configure { dpi: 144 })
                .unwrap_err()
                .to_string()
                .contains("source stopped")
        );
        assert!(shared.pending.lock().unwrap().commands.is_empty());
    }

    fn restoring_controller() -> Controller {
        Controller(Arc::new(Shared {
            thread: 0,
            alive: AtomicBool::new(true),
            restoring: AtomicBool::new(true),
            connection_changed: tokio::sync::watch::channel(()).0,
            notified: AtomicBool::new(false),
            pending: Mutex::new(Pending::default()),
        }))
    }

    #[derive(Default)]
    struct WakeCount(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn assert_waiting(wait: &mut std::pin::Pin<Box<impl std::future::Future>>) -> Arc<WakeCount> {
        let wakes = Arc::new(WakeCount::default());
        let waker = std::task::Waker::from(wakes.clone());
        let mut context = std::task::Context::from_waker(&waker);
        assert!(wait.as_mut().poll(&mut context).is_pending());
        wakes
    }

    #[tokio::test]
    async fn reconnect_waits_for_restoration_and_reads_its_published_ack() {
        let controller = restoring_controller();
        let (publish, updates) = tokio::sync::watch::channel(Arc::new(Update::default()));
        let mut waiting = Box::pin(controller.wait_for_connection());
        assert_waiting(&mut waiting);
        let restored = Update {
            app: Some(crate::AppView {
                info: crate::WindowInfo {
                    focus_ack: 42,
                    focus_revision: 17,
                    focus_ack_revision: 17,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        publish.send_replace(Arc::new(restored));
        // Publishing an update alone cannot admit input while cleanup is active.
        let wakes = assert_waiting(&mut waiting);
        controller.0.finish_restoration();
        assert!(wakes.0.load(Ordering::SeqCst) > 0, "no readiness wake");
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("restoration did not wake connection")
            .unwrap();
        assert_eq!(updates.borrow().app.as_ref().unwrap().info.focus_ack, 42);
        // A waiter created after the notification must also observe readiness.
        controller.wait_for_connection().await.unwrap();
    }

    #[tokio::test]
    async fn stopping_wakes_restoration_waiters_and_rejects_later_connections() {
        let controller = restoring_controller();
        let mut first = Box::pin(controller.wait_for_connection());
        let mut second = Box::pin(controller.wait_for_connection());
        let first_wakes = assert_waiting(&mut first);
        let second_wakes = assert_waiting(&mut second);
        controller.0.stop();
        assert!(
            first_wakes.0.load(Ordering::SeqCst) > 0,
            "first waiter not woken"
        );
        assert!(
            second_wakes.0.load(Ordering::SeqCst) > 0,
            "second waiter not woken"
        );
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(first, second)
        })
        .await
        .expect("stop did not wake all connections");
        for result in [first, second, controller.wait_for_connection().await] {
            assert!(result.unwrap_err().to_string().contains("source stopped"));
        }
        // Cleanup completion after stop never makes the source available again.
        controller.0.finish_restoration();
        assert!(controller.wait_for_connection().await.is_err());
    }
}
