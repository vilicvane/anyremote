//! A bounded, event-driven adapter for one real Explorer thumbnail flyout.
use crate::{Command, Surface, Update};
use anyhow::{Context, Result, ensure};
use anyremote_capture::{Capture, Target};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{Com::*, Threading::*, Variant::VARIANT},
        UI::{Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{BOOL, BSTR, HSTRING, w},
};

const WAKE: u32 = WM_APP + 43;
const MAX_COMMANDS: usize = 64;
thread_local! { static EVENTS: RefCell<Weak<Shared>> = const { RefCell::new(Weak::new()) }; }

pub struct Options {
    pub app_id: String,
    pub monitor: bool,
    /// Save full diagnostic frames and inspect the raw XAML UIA tree.
    pub diagnostics: bool,
    /// Unique per-run Global event, used by the VM management stop command.
    pub stop_event: String,
    pub log: PathBuf,
}

#[derive(Default)]
struct Pending {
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
    notified: AtomicBool,
    pending: Mutex<Pending>,
}
impl Shared {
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
    pub fn send(&self, command: Command) -> Result<()> {
        ensure!(self.0.alive.load(Ordering::Acquire), "source stopped");
        let mut pending = self.0.pending.lock().unwrap();
        if matches!(command, Command::Blur) {
            pending.commands.clear();
            pending.cancel = true;
        } else if matches!(command, Command::Move { .. })
            && matches!(pending.commands.back(), Some(Command::Move { .. }))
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
        pending.commands.clear();
        pending.cancel = true;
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

fn find_panel(explorer: u32, button: RECT, islands: &BTreeSet<usize>) -> Result<Option<HWND>> {
    struct Search {
        explorer: u32,
        button: RECT,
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
            let xaml = name == "xaml_windowedpopupclass"
                && rect(hwnd).is_ok_and(|r| near_button(r, search.button));
            if classic || xaml {
                search.found = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut search = Search {
        explorer,
        button,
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

fn taskbar_button(app_id: &str) -> Result<(HWND, RECT)> {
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
        let value = VARIANT::from(BSTR::from(expected));
        let condition = automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &value)?;
        let button = root
            .FindFirst(TreeScope_Descendants, &condition)
            .context("taskbar AutomationId was not found")?;
        ensure!(
            !button.CurrentIsOffscreen()?.as_bool(),
            "taskbar button is offscreen"
        );
        let bounds = button.CurrentBoundingRectangle()?;
        ensure!(
            bounds.right > bounds.left && bounds.bottom > bounds.top,
            "empty taskbar button bounds"
        );
        Ok((bar, bounds))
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
    options: Options,
    log: std::fs::File,
    publish: tokio::sync::watch::Sender<Arc<Update>>,
    shared: Arc<Shared>,
    update: Update,
    requested: bool,
    explorer: u32,
    panel: Option<HWND>,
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
}
impl State {
    fn record(&mut self, value: serde_json::Value) {
        let _ = writeln!(self.log, "{value}");
    }
    fn send(&mut self, message: impl Into<String>) {
        self.update.sequence += 1;
        self.update.foreground = unsafe { GetForegroundWindow() }.0 as u64;
        self.update.pointer_pressed = self.pressed;
        self.update.message = message.into();
        self.publish.send_replace(Arc::new(self.update.clone()));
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
    fn open(&mut self) -> Result<()> {
        if self.requested || self.pressed {
            self.cancel()?;
        }
        let (bar, bounds) = taskbar_button(&self.options.app_id)?;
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
        let found = find_panel(
            self.explorer,
            self.button_rect.context("no taskbar button")?,
            &self.islands,
        )?;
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
            anyremote_capture::Options {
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
        let (generation, x, y, transition) = match command {
            Command::Open => return self.open(),
            Command::Blur => return self.cancel(),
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
        ensure!(
            pid(hwnd) == self.explorer && unsafe { IsWindowVisible(hwnd).as_bool() },
            "preview identity changed"
        );
        ensure!(
            (self.alpha_island || array(rect(hwnd)?) == surface.rect)
                && Some(array(native_rect(hwnd)?)) == self.window_rect,
            "preview moved before input"
        );
        ensure!(self.update.width > 0, "preview has no current frame");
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
            self.record(
                json!({"event":"pointer_button","generation":generation,"x":x,"y":y,"down":down}),
            );
            self.send(if down {
                "Pointer button pressed"
            } else {
                "Pointer button released"
            });
        }
        Ok(())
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
        self.shared.alive.store(false, Ordering::Release);
        if !self.shutdown_complete
            && let Err(error) = self.cancel()
        {
            // Unwinding/error cleanup is best effort, not the acknowledged
            // shutdown path. A failed release must remain visible in evidence.
            self.record(json!({"event":"drop_cleanup_incomplete","pressed":self.pressed,"error":format!("{error:#}")}));
        }
    }
}

pub fn run(
    options: Options,
    publish: tokio::sync::watch::Sender<Arc<Update>>,
    ready: impl FnOnce(Controller),
) -> Result<()> {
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
        notified: AtomicBool::new(false),
        pending: Mutex::new(Pending::default()),
    });
    EVENTS.with_borrow_mut(|slot| *slot = Arc::downgrade(&shared));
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
        options,
        log,
        publish,
        shared: shared.clone(),
        update: Update::default(),
        requested: false,
        explorer: 0,
        panel: None,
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
    };
    state.send("Connected; open a taskbar preview");
    state.record(json!({"event":"stop_ready","name":state.options.stop_event}));
    ready(Controller(shared.clone()));
    let mut stopping = false;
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
            stopping = true;
            shared.alive.store(false, Ordering::Release);
            *shared.pending.lock().unwrap() = Pending::default();
            let result = state.cancel();
            if result.is_err() || state.pressed {
                state.record(json!({"event":"shutdown_incomplete","pressed":state.pressed,"error":result.err().map(|error|format!("{error:#}"))}));
                // Even a log I/O failure must not turn a pending release into
                // an ordinary exit. Keep the source available for another stop.
                let _ = state.log.flush();
                state.send("Shutdown incomplete; signal the stop event again to retry");
                continue;
            }
            writeln!(
                state.log,
                "{}",
                json!({"event":"shutdown_complete","pressed":false})
            )?;
            state.log.flush()?;
            state.shutdown_complete = true;
            break;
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
        if stopping {
            // Once shutdown begins this source cannot resume APP input. Only
            // another stop event may retry an unsuccessful release.
            continue;
        }
        if pending.cancel {
            let _ = state.cancel();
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
        let foreground = unsafe { GetForegroundWindow() }.0 as u64;
        if foreground != state.update.foreground {
            let message = state.update.message.clone();
            state.send(message);
        }
    }
    Ok(())
}
