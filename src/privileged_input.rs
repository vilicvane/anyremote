//! A single APP's input helper. It has no network listener and accepts one
//! kernel-authenticated process. The network host keeps geometry/gesture leases;
//! the helper independently checks desktop, APP ownership and injected key state.
use anyhow::{Context, Result, ensure};
#[path = "window_activation.rs"]
pub(crate) mod window_activation;
use anyremote_virtual_channel::{Pipe, Stop, current_user_sid, session_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    mem::size_of,
    sync::{Arc, Mutex, OnceLock},
};
use windows::{
    Win32::{
        Foundation::*,
        Security::*,
        System::{RemoteDesktop::ProcessIdToSessionId, Threading::*},
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::PCWSTR,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Key {
        vk: u16,
        scan: u16,
        flags: u32,
    },
    Mouse {
        x: i32,
        y: i32,
        data: u32,
        flags: u32,
    },
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    sequence: u64,
    action: Action,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Input {
        events: Vec<Event>,
    },
    Observe,
    Window {
        hwnd: usize,
        pid: u32,
        operation: WindowOperation,
    },
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WindowOperation {
    HitTest { x: i32, y: i32 },
    CancelCapture,
    ActivateForClick { x: i32, y: i32 },
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    sequence: u64,
    inserted: u32,
    error: Option<String>,
    windows: Vec<(usize, u64, u64)>,
    value: Option<i32>,
}

pub struct Handle(pub HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
pub fn process(pid: u32) -> Result<Handle> {
    Ok(Handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )?
    }))
}
pub fn integrity(process: HANDLE) -> Result<u32> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
    }
    let token = Handle(token);
    let mut size = 0;
    unsafe {
        let _ = GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut size);
    }
    ensure!(
        (size_of::<TOKEN_MANDATORY_LABEL>() as u32..=65536).contains(&size),
        "invalid token label size"
    );
    let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(data.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let sid = (*data.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        ensure!(IsValidSid(sid).as_bool(), "invalid integrity SID");
        let count = *GetSidSubAuthorityCount(sid);
        ensure!(count > 0, "empty integrity SID");
        Ok(*GetSidSubAuthority(sid, u32::from(count - 1)))
    }
}
fn same_session(pid: u32) -> Result<()> {
    let mut id = 0;
    unsafe {
        ProcessIdToSessionId(pid, &mut id)?;
    }
    ensure!(
        id == session_id()? && id > 0,
        "input helper peer belongs to another session"
    );
    Ok(())
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub fn ready_name(pipe: &str) -> Result<String> {
    let id = pipe
        .strip_prefix(r"\\.\pipe\AnyRemote.Input.")
        .context("invalid input pipe prefix")?;
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid input capability name"
    );
    Ok(format!(r"Local\AnyRemote.Input.Ready.{id}"))
}

struct Client {
    pipe: Option<Pipe>,
    server: Arc<Handle>,
    stop: Arc<Stop>,
    sequence: u64,
    changed: Arc<Handle>,
}
impl Client {
    fn exchange(&mut self, action: Action) -> Result<Reply> {
        self.sequence += 1;
        let sequence = self.sequence;
        let maximum = match &action {
            Action::Input { events } => events.len() as u32,
            _ => 0,
        };
        let result = (|| -> Result<Reply> {
            let pipe = self
                .pipe
                .as_ref()
                .context("privileged input connection is closed")?;
            pipe.write_message_timeout(&serde_json::to_vec(&Request { sequence, action })?, 2000)?;
            let reply: Reply = serde_json::from_slice(&pipe.read_message_timeout(2000)?)?;
            ensure!(
                reply.sequence == sequence
                    && reply.inserted <= maximum
                    && reply.windows.len() <= 4096,
                "invalid helper reply"
            );
            Ok(reply)
        })();
        if result.is_err() {
            self.stop.signal();
            self.pipe.take();
            unsafe {
                let _ = SetEvent(self.changed.0);
            }
        }
        result
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.stop.signal();
    }
}
static CLIENT: OnceLock<Mutex<Client>> = OnceLock::new();
static ERROR: Mutex<Option<String>> = Mutex::new(None);
pub fn last_error() -> Option<String> {
    ERROR.lock().unwrap().clone()
}
pub fn initialize(pipe: &str) -> Result<()> {
    let event = wide(&ready_name(pipe)?);
    let ready = Handle(unsafe { CreateEventW(None, true, false, PCWSTR(event.as_ptr()))? });
    let changed = Arc::new(Handle(unsafe {
        CreateEventW(
            None,
            false,
            false,
            PCWSTR(wide(&(ready_name(pipe)? + ".Changed")).as_ptr()),
        )?
    }));
    // A one-time startup deadline, not an input/capture polling timer.
    ensure!(
        unsafe { WaitForSingleObject(ready.0, 30000) } == WAIT_OBJECT_0,
        "privileged helper did not become ready"
    );
    let stop = Stop::new()?;
    let connected = Pipe::connect_scoped(pipe, session_id()?, &current_user_sid()?, stop.clone())?;
    let pid = connected.server_pid()?;
    same_session(pid)?;
    let server = process(pid)?;
    ensure!(
        integrity(server.0)? >= 0x3000,
        "input pipe server is not elevated"
    );
    let client = Client {
        pipe: Some(connected),
        server: Arc::new(server),
        stop,
        sequence: 0,
        changed,
    };
    ensure!(
        CLIENT.set(Mutex::new(client)).is_ok(),
        "input helper already initialized"
    );
    Ok(())
}
pub struct Observer {
    stop: Arc<Handle>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Observer {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
/// Relay elevated windows' lifetime/geometry revisions through the authenticated
/// helper, keeping their observation in the same integrity context as input.
pub fn observe(
    wake: Arc<crate::host_events::Signal>,
    book: Arc<Mutex<crate::host_events::WindowRevisions>>,
    root: usize,
    root_revision: Arc<std::sync::atomic::AtomicU64>,
) -> Result<Option<Observer>> {
    let Some(client) = CLIENT.get() else {
        return Ok(None);
    };
    let stop = Arc::new(Handle(unsafe { CreateEventW(None, true, false, None)? }));
    let thread_stop = stop.clone();
    let changed = client.lock().unwrap().changed.clone();
    let server = client.lock().unwrap().server.clone();
    let worker = std::thread::spawn(move || {
        let mut seen = BTreeMap::new();
        loop {
            let wait = unsafe {
                WaitForMultipleObjects(&[thread_stop.0, changed.0, server.0], false, INFINITE)
            };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            if wait.0 != WAIT_OBJECT_0.0 + 1 {
                let mut c = client.lock().unwrap();
                c.stop.signal();
                c.pipe.take();
                drop(c);
                *ERROR.lock().unwrap() = Some("privileged input helper exited".into());
                wake.notify(crate::host_events::CLOSED);
                break;
            }
            let result = client.lock().unwrap().exchange(Action::Observe);
            match result {
                Ok(reply) => {
                    let mut book = book.lock().unwrap();
                    let mut next = BTreeMap::new();
                    for (hwnd, life, geometry) in reply.windows {
                        let previous = seen.get(&hwnd).copied();
                        if previous != Some((life, geometry)) {
                            book.observe_privileged(
                                hwnd,
                                previous.is_none_or(|(old, _)| old != life),
                            );
                            if hwnd == root {
                                root_revision.fetch_add(1, std::sync::atomic::Ordering::Release);
                            }
                        }
                        next.insert(hwnd, (life, geometry));
                    }
                    seen = next;
                    drop(book);
                    wake.notify(crate::host_events::SURFACES | crate::host_events::CONTEXT);
                }
                Err(e) => {
                    *ERROR.lock().unwrap() = Some(format!("privileged event relay failed: {e:#}"));
                    wake.notify(crate::host_events::CLOSED);
                    break;
                }
            }
        }
    });
    Ok(Some(Observer {
        stop,
        worker: Some(worker),
    }))
}
/// Same signature as Win32 SendInput so all existing leases share one backend.
pub unsafe fn send_input(inputs: &[INPUT], cb: i32) -> u32 {
    *ERROR.lock().unwrap() = None;
    let Some(client) = CLIENT.get() else {
        return unsafe { SendInput(inputs, cb) };
    };
    let result = (|| -> Result<u32> {
        ensure!(
            cb == size_of::<INPUT>() as i32 && !inputs.is_empty() && inputs.len() <= 512,
            "invalid input batch"
        );
        let events = inputs
            .iter()
            .map(|input| unsafe {
                match input.r#type {
                    INPUT_KEYBOARD => {
                        let k = input.Anonymous.ki;
                        Ok(Event::Key {
                            vk: k.wVk.0,
                            scan: k.wScan,
                            flags: k.dwFlags.0,
                        })
                    }
                    INPUT_MOUSE => {
                        let m = input.Anonymous.mi;
                        Ok(Event::Mouse {
                            x: m.dx,
                            y: m.dy,
                            data: m.mouseData,
                            flags: m.dwFlags.0,
                        })
                    }
                    _ => anyhow::bail!("unsupported native input"),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let reply = client.lock().unwrap().exchange(Action::Input { events })?;
        *ERROR.lock().unwrap() = reply.error;
        Ok(reply.inserted)
    })();
    match result {
        Ok(n) => n,
        Err(e) => {
            *ERROR.lock().unwrap() = Some(format!("{e:#}"));
            0
        }
    }
}
// Only these two window operations cross the privilege boundary. There is no
// arbitrary message proxy; the helper revalidates the APP family for each call.
pub fn hit_test(hwnd: HWND, pid: u32, point: POINT) -> Result<i32> {
    window_operation(
        hwnd,
        pid,
        WindowOperation::HitTest {
            x: point.x,
            y: point.y,
        },
    )
}
pub fn cancel_capture(hwnd: HWND, pid: u32) -> Result<()> {
    window_operation(hwnd, pid, WindowOperation::CancelCapture).map(|_| ())
}
pub fn activate_for_click(hwnd: HWND, pid: u32, point: POINT) -> Result<(Option<bool>, bool)> {
    let result = window_operation(
        hwnd,
        pid,
        WindowOperation::ActivateForClick {
            x: point.x,
            y: point.y,
        },
    )?;
    Ok((
        match result & 3 {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        },
        result & 4 != 0,
    ))
}
fn window_operation(hwnd: HWND, pid: u32, operation: WindowOperation) -> Result<i32> {
    let Some(client) = CLIENT.get() else {
        return native_window_operation(hwnd, pid, operation);
    };
    let reply = client.lock().unwrap().exchange(Action::Window {
        hwnd: hwnd.0 as usize,
        pid,
        operation,
    })?;
    if let Some(error) = reply.error {
        anyhow::bail!("window helper: {error}");
    }
    reply.value.context("window helper omitted its result")
}
fn window_message(hwnd: HWND, message: u32, param: LPARAM) -> Result<i32> {
    let mut result = 0;
    unsafe {
        SetLastError(ERROR_SUCCESS);
        if SendMessageTimeoutW(
            hwnd,
            message,
            WPARAM(0),
            param,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            100,
            Some(&mut result),
        )
        .0 == 0
        {
            return Err(std::io::Error::last_os_error()).context(format!(
                "window message 0x{message:x} failed or exceeded its 100 ms deadline"
            ));
        }
    }
    Ok(result as i32)
}
fn native_window_operation(hwnd: HWND, pid: u32, operation: WindowOperation) -> Result<i32> {
    let mut actual = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut actual)) };
    ensure!(
        tid != 0 && actual == pid,
        "window operation target identity changed"
    );
    match operation {
        WindowOperation::ActivateForClick { x, y } => {
            let mut bounds = RECT::default();
            unsafe {
                GetWindowRect(hwnd, &mut bounds)?;
            }
            ensure!(
                x >= bounds.left && x < bounds.right && y >= bounds.top && y < bounds.bottom,
                "activation point is outside the selected window"
            );
            let result = window_activation::for_click(hwnd, pid, POINT { x, y })?;
            Ok(match result.foreground_requested {
                Some(true) => 1,
                Some(false) => 2,
                None => 0,
            } | if result.topmost_roundtrip { 4 } else { 0 })
        }
        WindowOperation::HitTest { x, y } => {
            ensure!(
                i16::try_from(x).is_ok() && i16::try_from(y).is_ok(),
                "hit-test point exceeds native coordinates"
            );
            window_message(
                hwnd,
                WM_NCHITTEST,
                LPARAM(((x as u16 as u32) | ((y as u16 as u32) << 16)) as isize),
            )
        }
        WindowOperation::CancelCapture => {
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            unsafe {
                GetGUIThreadInfo(tid, &mut gui)?;
            }
            let capture = gui.hwndCapture;
            if capture.0.is_null()
                || !(capture == hwnd || unsafe { IsChild(hwnd, capture).as_bool() })
            {
                return Ok(0);
            }
            let mut capture_pid = 0;
            unsafe {
                GetWindowThreadProcessId(capture, Some(&mut capture_pid));
            }
            ensure!(
                capture_pid == pid,
                "capture owner is outside the selected process"
            );
            window_message(capture, WM_CANCELMODE, LPARAM(0))?;
            unsafe {
                GetGUIThreadInfo(tid, &mut gui)?;
            }
            ensure!(
                gui.hwndCapture != capture,
                "control retained capture after WM_CANCELMODE"
            );
            Ok(0)
        }
    }
}
impl Event {
    fn native(self) -> INPUT {
        match self {
            Self::Key { vk, scan, flags } => INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: scan,
                        dwFlags: KEYBD_EVENT_FLAGS(flags),
                        ..Default::default()
                    },
                },
            },
            Self::Mouse { x, y, data, flags } => INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: x,
                        dy: y,
                        mouseData: data,
                        dwFlags: MOUSE_EVENT_FLAGS(flags),
                        ..Default::default()
                    },
                },
            },
        }
    }
    fn transition(self) -> Result<Option<(u32, bool)>> {
        match self {
            Self::Key { vk, scan, flags } => {
                ensure!(flags & !0xf == 0 && vk <= 0xfe, "invalid key flags or VK");
                let unicode = flags & KEYEVENTF_UNICODE.0 != 0;
                let scan_code = flags & KEYEVENTF_SCANCODE.0 != 0;
                ensure!(!(unicode && scan_code), "incompatible key modes");
                ensure!(
                    if unicode {
                        vk == 0 && scan >= 0x20
                    } else if scan_code {
                        vk == 0 && (1..=0x7f).contains(&scan)
                    } else {
                        vk > 0 && scan == 0
                    },
                    "invalid key identity"
                );
                let identity =
                    (u32::from(vk) << 16) | u32::from(scan) | ((flags & !KEYEVENTF_KEYUP.0) << 24);
                Ok(Some((identity, flags & KEYEVENTF_KEYUP.0 == 0)))
            }
            Self::Mouse { x, y, data, flags } => {
                const BUTTONS: &[(u32, u32)] = &[(2, 4), (8, 16), (32, 64), (128, 256)];
                if flags == 0xc001 {
                    ensure!(
                        (0..=65535).contains(&x) && (0..=65535).contains(&y) && data == 0,
                        "invalid absolute move"
                    );
                    return Ok(None);
                }
                ensure!(
                    x == 0 && y == 0,
                    "button/wheel input must not move the pointer"
                );
                if matches!(flags, 0x800 | 0x1000) {
                    ensure!(data != 0, "empty wheel input");
                    return Ok(None);
                }
                for (index, (down, up)) in BUTTONS.iter().enumerate() {
                    if flags == *down || flags == *up {
                        ensure!(
                            if index == 3 {
                                matches!(data, 1 | 2)
                            } else {
                                data == 0
                            },
                            "invalid button data"
                        );
                        return Ok(Some((
                            0xf0000000 + index as u32 + if index == 3 { data } else { 0 },
                            flags == *down,
                        )));
                    }
                }
                anyhow::bail!("invalid pointer flags")
            }
        }
    }
    fn release(self) -> Self {
        match self {
            Self::Key { vk, scan, flags } => Self::Key {
                vk,
                scan,
                flags: flags | KEYEVENTF_KEYUP.0,
            },
            Self::Mouse { x, y, data, flags } => Self::Mouse {
                x,
                y,
                data,
                flags: flags << 1,
            },
        }
    }
}
#[derive(Default, Clone)]
pub struct Lease {
    held: BTreeMap<u32, Event>,
}
impl Lease {
    fn validate(&self, event: Event, keyboard_allowed: bool, pointer_allowed: bool) -> Result<()> {
        let transition = event.transition()?;
        if let Some((key, false)) = transition {
            ensure!(self.held.contains_key(&key), "helper refuses an unowned UP");
            return Ok(());
        }
        match event {
            Event::Key { .. } => {
                ensure!(keyboard_allowed, "foreground is outside the selected APP")
            }
            Event::Mouse { flags: 0xc001, .. } if self.held.keys().any(|k| *k >= 0xf0000000) => {
                ensure!(keyboard_allowed, "drag foreground left the APP")
            }
            Event::Mouse { .. } => ensure!(
                pointer_allowed,
                "pointer target is outside the selected APP"
            ),
        }
        Ok(())
    }
    fn record(&mut self, event: Event) {
        if let Ok(Some((key, down))) = event.transition() {
            if down {
                self.held.insert(key, event);
            } else {
                self.held.remove(&key);
            }
        }
    }
    pub fn count(&self) -> usize {
        self.held.len()
    }
}
fn family(hwnd: HWND, root: HWND, pid: u32) -> bool {
    unsafe {
        if hwnd.0.is_null() {
            return false;
        }
        let mut actual = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut actual));
        actual == pid || anyremote_probe::window_family::owned_by(hwnd, root)
    }
}
fn default_desktop() -> Result<()> {
    let s = crate::session::snapshot();
    ensure!(
        s["thread_desktop"]["name"] == "Default"
            && s["input_desktop"]["name"] == "Default"
            && s["process_session"]["lock"]["locked"] == false
            && s["process_session"]["connection"]["state"]["value"] == 0,
        "input helper requires the active unlocked Default desktop"
    );
    Ok(())
}
fn physically_down(event: Event) -> bool {
    unsafe {
        let vk = match event {
            Event::Key { flags, .. } if flags & KEYEVENTF_UNICODE.0 != 0 => return false,
            Event::Key { vk, scan, flags } => {
                if vk != 0 {
                    u32::from(vk)
                } else {
                    let tid = GetWindowThreadProcessId(GetForegroundWindow(), None);
                    MapVirtualKeyExW(
                        u32::from(scan)
                            | if flags & KEYEVENTF_EXTENDEDKEY.0 != 0 {
                                0xe000
                            } else {
                                0
                            },
                        MAPVK_VSC_TO_VK_EX,
                        Some(GetKeyboardLayout(tid)),
                    )
                }
            }
            Event::Mouse { flags: 2, .. } => u32::from(VK_LBUTTON.0),
            Event::Mouse { flags: 8, .. } => u32::from(VK_RBUTTON.0),
            Event::Mouse { flags: 32, .. } => u32::from(VK_MBUTTON.0),
            Event::Mouse {
                flags: 128, data, ..
            } => u32::from(if data == 1 {
                VK_XBUTTON1.0
            } else {
                VK_XBUTTON2.0
            }),
            _ => return false,
        };
        vk != 0 && GetAsyncKeyState(vk as i32) < 0
    }
}
pub fn serve(path: &str, client_pid: u32, root: HWND, root_pid: u32) -> Result<serde_json::Value> {
    ensure!(
        integrity(unsafe { GetCurrentProcess() })? >= 0x3000,
        "input helper must be elevated"
    );
    same_session(client_pid)?;
    same_session(root_pid)?;
    default_desktop()?;
    let client = Arc::new(process(client_pid)?);
    let root_process = process(root_pid)?;
    let wake = crate::host_events::Signal::new();
    let watch = crate::host_events::DesktopWatch::start_for_target(wake.clone(), root)?;
    let revisions = watch.window_revisions();
    let root_lifetime = revisions.lock().unwrap().get(root.0 as usize).0;
    let stop = Stop::new()?;
    let pipe = Pipe::create_scoped(path, session_id()?, &current_user_sid()?, stop.clone())?;
    let ready = wide(&ready_name(path)?);
    let ready = Handle(unsafe { CreateEventW(None, true, false, PCWSTR(ready.as_ptr()))? });
    let changed = Arc::new(Handle(unsafe {
        CreateEventW(
            None,
            false,
            false,
            PCWSTR(wide(&(ready_name(path)? + ".Changed")).as_ptr()),
        )?
    }));
    let relay_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay_flag = relay_stop.clone();
    let relay_wake = wake.clone();
    let relay = std::thread::spawn(move || {
        loop {
            relay_wake.wait(None);
            if relay_flag.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            unsafe {
                let _ = SetEvent(changed.0);
            }
        }
    });
    unsafe {
        SetEvent(ready.0)?;
    }
    let monitor_stop = stop.clone();
    let monitor_client = client.clone();
    let monitor = std::thread::spawn(move || {
        // Cancels pending pipe I/O if the network host dies, including before connect.
        monitor_stop.wait_for_process(monitor_client.0);
    });
    let mut lease = Lease::default();
    let mut sequence = 0;
    let mut accepted = 0u64;
    let mut rejected = 0u64;
    let mut observed = BTreeMap::<usize, (u64, u64)>::new();
    let result = (|| -> Result<()> {
        pipe.accept()?;
        ensure!(
            pipe.client_pid()? == client_pid,
            "unexpected input helper client PID"
        );
        loop {
            let bytes = match pipe.read_message() {
                Ok(bytes) => bytes,
                Err(e)
                    if e.code() == ERROR_BROKEN_PIPE.to_hresult()
                        || (e.code() == ERROR_OPERATION_ABORTED.to_hresult() && stop.is_set()) =>
                {
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            let request: Request = serde_json::from_slice(&bytes)?;
            ensure!(
                request.sequence == sequence + 1
                    && match &request.action {
                        Action::Input { events } => !events.is_empty() && events.len() <= 512,
                        _ => true,
                    },
                "invalid helper request order or size"
            );
            sequence = request.sequence;
            if matches!(request.action, Action::Observe) {
                let snapshot = revisions.lock().unwrap().snapshot();
                let mut next = BTreeMap::new();
                for (hwnd, life, geometry) in snapshot {
                    let h = HWND(hwnd as *mut _);
                    // Keep one final revision for destroyed enrolled windows so
                    // an ABA lifetime cannot silently inherit capture/input state.
                    let mut pid = 0;
                    unsafe {
                        GetWindowThreadProcessId(h, Some(&mut pid));
                    }
                    let elevated = family(h, root, root_pid)
                        && process(pid)
                            .and_then(|p| integrity(p.0))
                            .is_ok_and(|rid| rid >= 0x3000);
                    if elevated || observed.contains_key(&hwnd) {
                        next.insert(hwnd, (life, geometry));
                    }
                }
                let windows = next.iter().map(|(&h, &(l, g))| (h, l, g)).collect();
                observed = next
                    .into_iter()
                    .filter(|(h, _)| family(HWND(*h as *mut _), root, root_pid))
                    .collect();
                pipe.write_message_timeout(
                    &serde_json::to_vec(&Reply {
                        sequence,
                        inserted: 0,
                        error: None,
                        windows,
                        value: None,
                    })?,
                    2000,
                )?;
                continue;
            }
            let mut inserted = 0;
            let mut value = None;
            let applied = (|| -> Result<()> {
                default_desktop()?;
                ensure!(
                    unsafe { WaitForSingleObject(client.0, 0) } == WAIT_TIMEOUT
                        && unsafe { WaitForSingleObject(root_process.0, 0) } == WAIT_TIMEOUT,
                    "bound APP or network host exited"
                );
                let mut actual = 0;
                unsafe {
                    GetWindowThreadProcessId(root, Some(&mut actual));
                }
                ensure!(
                    actual == root_pid
                        && revisions.lock().unwrap().get(root.0 as usize).0 == root_lifetime,
                    "root window lifetime ended"
                );
                ensure!(
                    watch.health().load(std::sync::atomic::Ordering::Acquire),
                    "desktop watcher stopped"
                );
                if let Action::Window {
                    hwnd,
                    pid,
                    operation,
                } = request.action
                {
                    let target = HWND(hwnd as *mut _);
                    same_session(pid)?;
                    let pinned = process(pid)?;
                    ensure!(
                        unsafe { WaitForSingleObject(pinned.0, 0) } == WAIT_TIMEOUT
                            && family(target, root, root_pid),
                        "window operation is outside the selected APP"
                    );
                    if matches!(operation, WindowOperation::CancelCapture) {
                        ensure!(
                            lease.held.keys().any(|k| *k >= 0xf0000000),
                            "capture cancellation requires an owned pointer press"
                        );
                    }
                    if matches!(operation, WindowOperation::ActivateForClick { .. }) {
                        ensure!(
                            !lease.held.keys().any(|k| *k >= 0xf0000000),
                            "activation cannot interrupt an owned pointer press"
                        );
                    }
                    value = Some(native_window_operation(target, pid, operation)?);
                    return Ok(());
                }
                let Action::Input { events } = &request.action else {
                    unreachable!()
                };
                let mut proposed = lease.clone();
                let keyboard_allowed = family(unsafe { GetForegroundWindow() }, root, root_pid);
                let mut point = POINT::default();
                unsafe {
                    GetCursorPos(&mut point)?;
                }
                for &event in events {
                    if let Event::Mouse {
                        x,
                        y,
                        flags: 0xc001,
                        ..
                    } = event
                    {
                        unsafe {
                            point.x = GetSystemMetrics(SM_XVIRTUALSCREEN)
                                + (i64::from(x)
                                    * i64::from(GetSystemMetrics(SM_CXVIRTUALSCREEN) - 1)
                                    / 65535) as i32;
                            point.y = GetSystemMetrics(SM_YVIRTUALSCREEN)
                                + (i64::from(y)
                                    * i64::from(GetSystemMetrics(SM_CYVIRTUALSCREEN) - 1)
                                    / 65535) as i32;
                        }
                    }
                    proposed.validate(
                        event,
                        keyboard_allowed,
                        family(unsafe { WindowFromPoint(point) }, root, root_pid),
                    )?;
                    if let Some((key, true)) = event.transition()? {
                        ensure!(
                            lease.held.contains_key(&key) || !physically_down(event),
                            "key or button is already down outside this input lease"
                        );
                    }
                    proposed.record(event);
                }
                let native: Vec<_> = events.iter().map(|e| e.native()).collect();
                inserted = unsafe { SendInput(&native, size_of::<INPUT>() as i32) };
                for &event in events.iter().take(inserted as usize) {
                    lease.record(event)
                }
                accepted += u64::from(inserted);
                ensure!(
                    inserted as usize == native.len(),
                    "privileged SendInput accepted only {inserted} of {} transitions",
                    native.len()
                );
                Ok(())
            })();
            if applied.is_err() {
                rejected += 1;
            }
            pipe.write_message_timeout(
                &serde_json::to_vec(&Reply {
                    sequence,
                    inserted,
                    error: applied.err().map(|e| format!("{e:#}")),
                    windows: vec![],
                    value,
                })?,
                2000,
            )?;
        }
        Ok(())
    })();
    // No new DOWNs can occur after the only authorized connection closes.
    drop(pipe);
    stop.signal();
    let _ = monitor.join();
    relay_stop.store(true, std::sync::atomic::Ordering::Release);
    wake.notify(crate::host_events::CLOSED);
    let _ = relay.join();
    let before_cleanup = lease.count();
    // A desktop switch is a security boundary. Wait for its notification before
    // releasing Default-desktop keys; never inject those releases into Winlogon.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    while lease.count() > 0 && default_desktop().is_err() {
        if wake.wait(Some(deadline)) == 0 {
            break;
        }
    }
    if default_desktop().is_ok() {
        for event in lease.held.clone().values() {
            let up = event.release();
            if unsafe { SendInput(&[up.native()], size_of::<INPUT>() as i32) } == 1 {
                lease.record(up);
            }
        }
    }
    Ok(
        serde_json::json!({"client_pid":client_pid,"root_pid":root_pid,"root_hwnd":root.0 as usize,"integrity":integrity(unsafe{GetCurrentProcess()})?,"requests":sequence,"accepted":accepted,"rejected":rejected,"cleanup_released":before_cleanup-lease.count(),"pending_releases":lease.count(),"error":result.err().map(|e|format!("{e:#}"))}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ownership_survives_focus_change_without_new_downs() {
        let down = Event::Key {
            vk: 0,
            scan: 0x1d,
            flags: 8,
        };
        let up = down.release();
        let mut lease = Lease::default();
        assert!(lease.validate(up, true, true).is_err());
        assert!(lease.validate(down, false, true).is_err());
        lease.validate(down, true, false).unwrap();
        lease.record(down);
        lease.validate(up, false, false).unwrap();
        lease.record(up);
        assert_eq!(lease.count(), 0);
    }
    #[test]
    fn raw_scan_unicode_and_extended_identities_do_not_collide() {
        let mut lease = Lease::default();
        for event in [
            Event::Key {
                vk: 0,
                scan: 0x1d,
                flags: 8,
            },
            Event::Key {
                vk: 0,
                scan: 0x1d,
                flags: 9,
            },
            Event::Key {
                vk: 0,
                scan: 0x41,
                flags: 4,
            },
            Event::Key {
                vk: 0x41,
                scan: 0,
                flags: 0,
            },
        ] {
            lease.record(event)
        }
        assert_eq!(lease.count(), 4);
    }
    #[test]
    fn invalid_mixed_flags_and_external_pointer_are_rejected() {
        let lease = Lease::default();
        for event in [
            Event::Key {
                vk: 0,
                scan: 0x41,
                flags: 12,
            },
            Event::Mouse {
                x: 0,
                y: 0,
                data: 0,
                flags: 6,
            },
            Event::Mouse {
                x: 65536,
                y: 0,
                data: 0,
                flags: 0xc001,
            },
        ] {
            assert!(lease.validate(event, true, true).is_err())
        }
        assert!(
            lease
                .validate(
                    Event::Mouse {
                        x: 0,
                        y: 0,
                        data: 0,
                        flags: 2
                    },
                    true,
                    false
                )
                .is_err()
        );
    }
}
