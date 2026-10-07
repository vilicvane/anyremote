//! Coalesced event wakeups for the host. No polling or input injection occurs here.
//! Hooks and the WTS notification window live and are destroyed on one thread.
#![allow(dead_code)]

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT,
            WPARAM,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            Threading::{
                CreateEventW, GetCurrentThreadId, INFINITE, SetEvent, WaitForSingleObject,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

pub const INPUT: u32 = 1;
pub const FRAME: u32 = 2;
pub const CONTEXT: u32 = 4;
pub const CLOSED: u32 = 8;
pub const STYLE: u32 = 16;
pub const SURFACES: u32 = 32;
pub const IME: u32 = 64;

#[derive(Default)]
pub struct WindowRevisions {
    entries: HashMap<usize, (u64, u64)>,
    shapes: HashMap<usize, WindowShape>,
    clock: u64,
    base: u64,
}
impl WindowRevisions {
    pub fn snapshot(&self) -> Vec<(usize, u64, u64)> {
        self.entries
            .keys()
            .map(|&hwnd| {
                let (life, geometry) = self.get(hwnd);
                (hwnd, life, geometry)
            })
            .collect()
    }
    pub fn observe_privileged(&mut self, hwnd: usize, lifecycle: bool) {
        self.record(hwnd, lifecycle);
    }
    pub fn get(&self, hwnd: usize) -> (u64, u64) {
        self.entries
            .get(&hwnd)
            .copied()
            .unwrap_or((self.base, self.base))
    }
    fn record(&mut self, hwnd: usize, lifecycle: bool) {
        self.clock += 1;
        if self.entries.len() >= 4096 && !self.entries.contains_key(&hwnd) {
            self.entries.clear();
            self.shapes.clear();
            self.base = self.clock;
        }
        let entry = self.entries.entry(hwnd).or_insert((self.base, self.base));
        if lifecycle {
            entry.0 = self.clock;
        }
        entry.1 = self.clock;
    }
    fn location(&mut self, hwnd: usize, shape: Option<WindowShape>) {
        // LOCATIONCHANGE includes translation. Pixels are window-relative: a
        // move must not retire WGC or invalidate an otherwise current image.
        // Sample at the event boundary so a resize away and back still advances
        // the image revision, even if the main loop observes only the final size.
        if let Some(shape) = shape {
            if self.shapes.insert(hwnd, shape) == Some(shape) {
                return;
            }
        } else {
            self.shapes.remove(&hwnd);
        }
        self.record(hwnd, false);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowShape([i32; 11]);
impl WindowShape {
    fn read(hwnd: HWND) -> Option<Self> {
        use windows::Win32::{
            Foundation::{POINT, RECT},
            Graphics::{
                Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
                Gdi::ClientToScreen,
            },
            UI::HiDpi::GetDpiForWindow,
        };
        unsafe {
            let mut window = RECT::default();
            let mut client = RECT::default();
            let mut image = RECT::default();
            let mut origin = POINT::default();
            GetWindowRect(hwnd, &mut window).ok()?;
            GetClientRect(hwnd, &mut client).ok()?;
            if !ClientToScreen(hwnd, &mut origin).as_bool() {
                return None;
            }
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut image as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
            .ok()?;
            Some(Self([
                window.right - window.left,
                window.bottom - window.top,
                client.right - client.left,
                client.bottom - client.top,
                origin.x - window.left,
                origin.y - window.top,
                image.left - window.left,
                image.top - window.top,
                image.right - image.left,
                image.bottom - image.top,
                GetDpiForWindow(hwnd) as i32,
            ]))
        }
    }
}

/// Capture items create native windows even with a free-threaded frame pool.
/// Their owning thread must dispatch messages for lifetime notifications. This
/// auto-reset event also wakes on commands/frames without a polling interval.
pub struct MessageWake(StopEvent);
impl MessageWake {
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self(StopEvent(unsafe {
            CreateEventW(None, false, false, None)?
        }))))
    }
    pub fn notify(&self) {
        unsafe {
            let _ = SetEvent(self.0.0);
        }
    }
    pub fn wait(&self) -> Result<()> {
        self.wait_until(None)
    }
    pub fn wait_until(&self, deadline: Option<Instant>) -> Result<()> {
        unsafe {
            let milliseconds = match deadline {
                None => INFINITE,
                Some(end) => end
                    .saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(u32::MAX as u128 - 1) as u32,
            };
            let result = MsgWaitForMultipleObjectsEx(
                Some(&[self.0.0]),
                milliseconds,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            ensure!(
                result == WAIT_TIMEOUT
                    || result.0 == WAIT_OBJECT_0.0
                    || result.0 == WAIT_OBJECT_0.0 + 1,
                "capture message wait failed: {}",
                result.0
            );
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                ensure!(
                    message.message != WM_QUIT,
                    "capture thread received WM_QUIT"
                );
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Signal {
    pending: Mutex<u32>,
    changed: Condvar,
}

impl Signal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn notify(&self, bits: u32) {
        if bits == 0 {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *pending |= bits;
        self.changed.notify_one();
    }

    /// Return all pending bits, or zero when the caller's absolute deadline ends.
    /// The predicate and wait use one mutex, so pre-wait notifications are retained.
    pub fn wait(&self, deadline: Option<Instant>) -> u32 {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while *pending == 0 {
            pending = if let Some(deadline) = deadline {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return 0;
                };
                self.changed
                    .wait_timeout(pending, remaining)
                    .unwrap_or_else(|error| error.into_inner())
                    .0
            } else {
                self.changed
                    .wait(pending)
                    .unwrap_or_else(|error| error.into_inner())
            };
        }
        std::mem::take(&mut *pending)
    }
}

struct StopEvent(HANDLE);
// Kernel event handles support SetEvent and waits from different threads. Arc
// keeps the handle alive until both the waiting thread and the owner release it.
unsafe impl Send for StopEvent {}
unsafe impl Sync for StopEvent {}
impl Drop for StopEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

thread_local! {
    static WATCH_SIGNAL: RefCell<Option<Arc<Signal>>> = const { RefCell::new(None) };
    static WATCH_GEOMETRY: RefCell<Option<(usize, Arc<AtomicU64>)>> = const { RefCell::new(None) };
    static WATCH_WINDOWS: RefCell<Option<Arc<Mutex<WindowRevisions>>>> = const { RefCell::new(None) };
}

fn notify_context() {
    let _ = WATCH_SIGNAL.try_with(|slot| {
        if let Ok(signal) = slot.try_borrow()
            && let Some(signal) = signal.as_ref()
        {
            signal.notify(CONTEXT);
        }
    });
}

unsafe extern "system" fn win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    _child: i32,
    _thread: u32,
    _time_ms: u32,
) {
    if object == OBJID_WINDOW.0
        && !hwnd.0.is_null()
        && matches!(
            event,
            EVENT_OBJECT_CREATE
                | EVENT_OBJECT_DESTROY
                | EVENT_OBJECT_SHOW
                | EVENT_OBJECT_HIDE
                | EVENT_OBJECT_LOCATIONCHANGE
        )
    {
        WATCH_WINDOWS.with(|slot| {
            if let Some(book) = slot.borrow().as_ref() {
                let mut book = book.lock().unwrap();
                if event == EVENT_OBJECT_LOCATIONCHANGE {
                    book.location(hwnd.0 as usize, WindowShape::read(hwnd));
                } else {
                    book.record(
                        hwnd.0 as usize,
                        matches!(event, EVENT_OBJECT_CREATE | EVENT_OBJECT_DESTROY),
                    );
                    if let Some(shape) = WindowShape::read(hwnd) {
                        book.shapes.insert(hwnd.0 as usize, shape);
                    } else {
                        book.shapes.remove(&(hwnd.0 as usize));
                    }
                }
            }
        });
    }
    if object == OBJID_WINDOW.0
        || matches!(
            event,
            EVENT_SYSTEM_FOREGROUND
                | EVENT_SYSTEM_MENUSTART
                | EVENT_SYSTEM_MENUEND
                | EVENT_SYSTEM_MENUPOPUPSTART
                | EVENT_SYSTEM_MENUPOPUPEND
        )
    {
        WATCH_SIGNAL.with(|slot| {
            if let Some(signal) = slot.borrow().as_ref() {
                signal.notify(SURFACES);
            }
        });
    }
    if event == EVENT_OBJECT_LOCATIONCHANGE && object == OBJID_WINDOW.0 {
        let _ = WATCH_GEOMETRY.try_with(|slot| {
            if let Ok(value) = slot.try_borrow()
                && let Some((target, revision)) = value.as_ref()
                && *target == hwnd.0 as usize
            {
                revision.fetch_add(1, Ordering::AcqRel);
            }
        });
    }
    notify_context();
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_WTSSESSION_CHANGE => {
            notify_context();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

struct Registration {
    instance: HINSTANCE,
    class: Vec<u16>,
    registered_class: bool,
    window: HWND,
    session_registered: bool,
    hooks: Vec<HWINEVENTHOOK>,
}

impl Registration {
    fn create() -> Result<Self> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class: Vec<u16> = format!(
                "AnyRemoteHostEvents-{}-{}",
                std::process::id(),
                GetCurrentThreadId()
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            let mut registration = Self {
                instance,
                class,
                registered_class: false,
                window: HWND::default(),
                session_registered: false,
                hooks: Vec::new(),
            };
            let class = WNDCLASSW {
                hInstance: instance,
                lpfnWndProc: Some(window_proc),
                lpszClassName: PCWSTR(registration.class.as_ptr()),
                ..Default::default()
            };
            ensure!(
                RegisterClassW(&class) != 0,
                "register event notification window: {}",
                windows::core::Error::from_thread()
            );
            registration.registered_class = true;
            registration.window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                PCWSTR(registration.class.as_ptr()),
                w!(""),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )
            .context("create message-only event notification window")?;
            WTSRegisterSessionNotification(registration.window, NOTIFY_FOR_THIS_SESSION)
                .context("register current-session lock/unlock notifications")?;
            registration.session_registered = true;
            for event in [
                EVENT_OBJECT_CREATE,
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_REORDER,
                EVENT_SYSTEM_MENUSTART,
                EVENT_SYSTEM_MENUEND,
                EVENT_SYSTEM_MENUPOPUPSTART,
                EVENT_SYSTEM_MENUPOPUPEND,
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_CAPTURESTART,
                EVENT_SYSTEM_CAPTUREEND,
                EVENT_SYSTEM_MOVESIZESTART,
                EVENT_SYSTEM_MOVESIZEEND,
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZEEND,
                EVENT_OBJECT_NAMECHANGE,
                EVENT_OBJECT_FOCUS,
                EVENT_OBJECT_DESTROY,
                EVENT_OBJECT_HIDE,
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_VALUECHANGE,
                EVENT_OBJECT_STATECHANGE,
                EVENT_OBJECT_SELECTION,
                EVENT_OBJECT_SELECTIONADD,
                EVENT_OBJECT_SELECTIONREMOVE,
                EVENT_OBJECT_SELECTIONWITHIN,
            ] {
                let hook = SetWinEventHook(
                    event,
                    event,
                    None,
                    Some(win_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                ensure!(
                    !hook.0.is_null(),
                    "register WinEvent {event:#x}: {}",
                    windows::core::Error::from_thread()
                );
                registration.hooks.push(hook);
            }
            Ok(registration)
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            for hook in self.hooks.drain(..) {
                let _ = UnhookWinEvent(hook);
            }
            if self.session_registered {
                let _ = WTSUnRegisterSessionNotification(self.window);
            }
            if !self.window.0.is_null() {
                let _ = DestroyWindow(self.window);
            }
            if self.registered_class {
                let _ = UnregisterClassW(PCWSTR(self.class.as_ptr()), Some(self.instance));
            }
        }
    }
}

pub struct DesktopWatch {
    thread_id: u32,
    stop: Arc<StopEvent>,
    thread: Option<JoinHandle<()>>,
    alive: Arc<AtomicBool>,
    geometry_revision: Arc<AtomicU64>,
    window_revisions: Arc<Mutex<WindowRevisions>>,
}

struct ObserverHealth(Arc<AtomicBool>);
impl Drop for ObserverHealth {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl DesktopWatch {
    pub fn start(signal: Arc<Signal>) -> Result<Self> {
        Self::start_for_target(signal, HWND::default())
    }
    pub fn start_for_target(signal: Arc<Signal>, target: HWND) -> Result<Self> {
        let target = target.0 as usize;
        let window_revisions = Arc::new(Mutex::new(WindowRevisions::default()));
        let thread_windows = window_revisions.clone();
        let geometry_revision = Arc::new(AtomicU64::new(1));
        let thread_revision = geometry_revision.clone();
        let stop = Arc::new(StopEvent(unsafe { CreateEventW(None, true, false, None) }?));
        let thread_stop = stop.clone();
        let alive = Arc::new(AtomicBool::new(false));
        let thread_alive = alive.clone();
        let (ready, started) = mpsc::sync_channel::<Result<u32, String>>(1);
        let thread = thread::Builder::new()
            .name("app-desktop-events".into())
            .spawn(move || {
                let health = ObserverHealth(thread_alive.clone());
                WATCH_SIGNAL.with(|slot| slot.replace(Some(signal.clone())));
                WATCH_GEOMETRY.with(|slot| slot.replace(Some((target, thread_revision))));
                WATCH_WINDOWS.with(|slot| slot.replace(Some(thread_windows)));
                let registration = match Registration::create() {
                    Ok(registration) => registration,
                    Err(error) => {
                        let _ = ready.send(Err(format!("{error:#}")));
                        WATCH_SIGNAL.with(|slot| slot.replace(None));
                        signal.notify(CLOSED);
                        return;
                    }
                };
                let thread_id = unsafe { GetCurrentThreadId() };
                thread_alive.store(true, Ordering::Release);
                if ready.send(Ok(thread_id)).is_ok() {
                    signal.notify(CONTEXT);
                    // The native stop event also wakes this wait if a full message
                    // queue prevents PostThreadMessage(WM_QUIT). No periodic timeout.
                    'messages: loop {
                        let result = unsafe {
                            MsgWaitForMultipleObjectsEx(
                                Some(&[thread_stop.0]),
                                INFINITE,
                                QS_ALLINPUT,
                                MWMO_INPUTAVAILABLE,
                            )
                        };
                        if result == WAIT_OBJECT_0 {
                            break;
                        }
                        if result.0 != WAIT_OBJECT_0.0 + 1 {
                            break;
                        }
                        let mut message = MSG::default();
                        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool()
                        {
                            if unsafe { WaitForSingleObject(thread_stop.0, 0) } == WAIT_OBJECT_0 {
                                break 'messages;
                            }
                            if message.message == WM_QUIT {
                                break 'messages;
                            }
                            unsafe {
                                DispatchMessageW(&message);
                            }
                        }
                    }
                }
                drop(health);
                drop(registration);
                WATCH_SIGNAL.with(|slot| slot.replace(None));
                WATCH_GEOMETRY.with(|slot| slot.replace(None));
                WATCH_WINDOWS.with(|slot| slot.replace(None));
                signal.notify(CLOSED);
            })
            .context("start desktop event observer thread")?;
        match started.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                stop,
                thread: Some(thread),
                alive,
                geometry_revision,
                window_revisions,
            }),
            result => {
                unsafe {
                    let _ = SetEvent(stop.0);
                }
                let _ = thread.join();
                anyhow::bail!(
                    "desktop event observer did not start: {}",
                    match result {
                        Ok(Err(error)) => error,
                        Err(error) => error.to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    }
                )
            }
        }
    }
    /// Counts every delivered target window geometry event, even when several
    /// notifications coalesce into one wake or the rectangle changes A-B-A.
    pub fn geometry_revision(&self) -> Arc<AtomicU64> {
        self.geometry_revision.clone()
    }

    pub fn health(&self) -> Arc<AtomicBool> {
        self.alive.clone()
    }
    pub fn window_revisions(&self) -> Arc<Mutex<WindowRevisions>> {
        self.window_revisions.clone()
    }
}

impl Drop for DesktopWatch {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            let _ = SetEvent(self.stop.0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn translation_retains_pixels_but_resize_aba_advances_revision() {
        let mut book = WindowRevisions::default();
        let a = WindowShape([100; 11]);
        let mut b = a;
        b.0[0] += 10;
        book.record(123, true);
        book.location(123, Some(a));
        let before = book.get(123);
        for _ in 0..100 {
            book.location(123, Some(a));
        }
        assert_eq!(book.get(123), before);
        book.location(123, Some(b));
        book.location(123, Some(a));
        assert_eq!(book.get(123).0, before.0);
        assert!(book.get(123).1 > before.1);
        book.record(123, true);
        assert!(book.get(123).0 > before.0);
    }
    #[test]
    fn auxiliary_lifetimes_and_aba_layout_events_remain_distinct() {
        let mut book = WindowRevisions::default();
        book.record(123, true);
        let first = book.get(123);
        book.record(123, false);
        book.record(123, false);
        let moved = book.get(123);
        assert_eq!(moved.0, first.0);
        assert!(moved.1 > first.1);
        book.record(123, true);
        book.record(123, true);
        let reused = book.get(123);
        assert!(reused.0 > moved.0);
        for hwnd in 1000..6000 {
            book.record(hwnd, true);
        }
        assert!(book.entries.len() <= 4096);
        assert_ne!(book.get(123), reused);
    }
    use std::time::Duration;

    #[test]
    fn capture_deadline_expiry_is_a_normal_wakeup() {
        let wake = MessageWake::new().unwrap();
        wake.wait_until(Some(Instant::now())).unwrap();
        wake.wait_until(Some(Instant::now() + Duration::from_millis(2)))
            .unwrap();
        wake.notify();
        wake.wait().unwrap();
    }

    #[test]
    fn capture_wake_dispatches_native_messages_and_keeps_pre_wait_notifications() {
        unsafe extern "system" fn callback(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe {
                if message == WM_NCCREATE {
                    let create = &*(lparam.0 as *const CREATESTRUCTW);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
                }
                if message == WM_APP + 19 {
                    let count = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AtomicU64;
                    (*count).fetch_add(1, Ordering::Relaxed);
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }
        let wake = MessageWake::new().unwrap();
        let count = AtomicU64::new(0);
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(callback),
                hInstance: GetModuleHandleW(None).unwrap().into(),
                lpszClassName: w!("AnyRemoteCaptureWakeTest"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class.lpszClassName,
                w!(""),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(class.hInstance),
                Some((&count as *const AtomicU64).cast()),
            )
            .unwrap();
            PostMessageW(Some(hwnd), WM_APP + 19, WPARAM(0), LPARAM(0)).unwrap();
            wake.notify();
            let outcome = wake.wait_until(Some(Instant::now() + Duration::from_secs(2)));
            DestroyWindow(hwnd).unwrap();
            UnregisterClassW(class.lpszClassName, Some(class.hInstance)).unwrap();
            outcome.unwrap();
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn queued_notifications_coalesce_and_are_consumed_once() {
        let signal = Signal::new();
        signal.notify(INPUT);
        signal.notify(FRAME | INPUT);
        assert_eq!(signal.wait(None), INPUT | FRAME);
        assert_eq!(signal.wait(Some(Instant::now())), 0);
    }

    #[test]
    fn notification_wakes_a_waiting_consumer_without_a_timer() {
        let signal = Signal::new();
        let consumer = signal.clone();
        let waiter =
            thread::spawn(move || consumer.wait(Some(Instant::now() + Duration::from_secs(2))));
        signal.notify(CONTEXT);
        assert_eq!(waiter.join().unwrap(), CONTEXT);
    }

    #[test]
    fn absolute_deadline_does_not_consume_later_notifications() {
        let signal = Signal::new();
        assert_eq!(signal.wait(Some(Instant::now())), 0);
        signal.notify(CLOSED);
        assert_eq!(signal.wait(Some(Instant::now())), CLOSED);
    }
    #[test]
    fn coalesced_target_events_retain_each_geometry_revision_but_ignore_caret_motion() {
        let signal = Signal::new();
        let revision = Arc::new(AtomicU64::new(4));
        WATCH_SIGNAL.with(|slot| slot.replace(Some(signal.clone())));
        WATCH_GEOMETRY.with(|slot| slot.replace(Some((123, revision.clone()))));
        unsafe {
            win_event(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_LOCATIONCHANGE,
                HWND(123usize as *mut _),
                OBJID_WINDOW.0,
                0,
                0,
                0,
            );
            win_event(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_LOCATIONCHANGE,
                HWND(123usize as *mut _),
                OBJID_WINDOW.0,
                0,
                0,
                0,
            );
            win_event(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_LOCATIONCHANGE,
                HWND(123usize as *mut _),
                OBJID_CARET.0,
                0,
                0,
                0,
            );
            win_event(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_LOCATIONCHANGE,
                HWND(456usize as *mut _),
                OBJID_WINDOW.0,
                0,
                0,
                0,
            );
        }
        assert_eq!(revision.load(Ordering::Acquire), 6);
        assert_eq!(signal.wait(None), CONTEXT | SURFACES);
        assert_eq!(signal.wait(Some(Instant::now())), 0);
        WATCH_SIGNAL.with(|slot| slot.replace(None));
        WATCH_GEOMETRY.with(|slot| slot.replace(None));
    }
}
