//! Input checks are independent of target lifetime, so closed windows can clean up.
use crate::Error;
use std::{
    cell::RefCell,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, WAIT_TIMEOUT, WPARAM},
        System::{RemoteDesktop::*, StationsAndDesktops::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, PWSTR, w},
};

const SESSION_ACTIVE_UNLOCKED: u8 = 1;
const SESSION_BLOCKED: u8 = 2;
const WM_REFRESH_SESSION: u32 = WM_APP + 1;
/// Bounded multi-stage settle retry delays on the background monitor thread
/// when a non-block transition (`UNLOCK`/`CONNECT`) or transient WTS RPC error
/// precedes `WTSSessionInfoEx` settling to `WTSActive + UNLOCK`.
const SETTLE_RETRY_DELAYS_MS: &[u32] = &[25, 100, 300];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Desktop {
    session: u32,
    station: String,
    name: String,
}

fn object_name(handle: HANDLE) -> Result<String, Error> {
    let mut bytes = 0;
    // SAFETY: A size-only query writes only the supplied length.
    unsafe {
        let _ = GetUserObjectInformationW(handle, UOI_NAME, None, 0, Some(&mut bytes));
    }
    if bytes == 0 || bytes > 65536 || bytes % 2 != 0 {
        return Err(Error::WrongDesktop);
    }
    let mut text = vec![0u16; bytes as usize / 2];
    // SAFETY: The aligned UTF-16 buffer has exactly the queried byte capacity.
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(text.as_mut_ptr().cast()),
            bytes,
            None,
        )
    }
    .map_err(|e| Error::native("GetUserObjectInformationW", e))?;
    let end = text
        .iter()
        .position(|&ch| ch == 0)
        .ok_or(Error::WrongDesktop)?;
    String::from_utf16(&text[..end]).map_err(|_| Error::WrongDesktop)
}

fn query_wts_session_unlocked(session: u32) -> Result<bool, Error> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: WTS allocates the returned buffer; pointers remain valid until freed below.
    unsafe {
        WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut buffer, &mut bytes)
    }
    .map_err(|e| Error::native("WTSQuerySessionInformationW", e))?;
    let valid = if !buffer.is_null() && bytes as usize >= size_of::<WTSINFOEXW>() {
        // SAFETY: WTSInfoEx query returned sufficient native structure bytes.
        let info = unsafe { buffer.0.cast::<WTSINFOEXW>().read_unaligned() };
        // SAFETY: Level 1 selects this union member, checked before reading it.
        info.Level == 1
            && unsafe {
                let state = info.Data.WTSInfoExLevel1;
                state.SessionId == session
                    && state.SessionState == WTSActive
                    && state.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
            }
    } else {
        false
    };
    // SAFETY: Buffer came from the WTS allocator (a null value is harmless).
    unsafe {
        WTSFreeMemory(buffer.0.cast());
    }
    Ok(valid)
}

fn is_immediate_block_notification(event: u32) -> bool {
    matches!(
        event,
        WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT | WTS_SESSION_LOGOFF
    )
}

fn next_settle_retry_stage(current: Option<usize>) -> Option<usize> {
    match current {
        None => (!SETTLE_RETRY_DELAYS_MS.is_empty()).then_some(0),
        Some(stage) if stage + 1 < SETTLE_RETRY_DELAYS_MS.len() => Some(stage + 1),
        Some(_) => None,
    }
}

struct MonitorTls {
    session: u32,
    dirty: bool,
    last_was_block: bool,
    state: Option<Arc<AtomicU8>>,
    refresh_queued: Option<Arc<AtomicBool>>,
}

thread_local! {
    static MONITOR_TLS: RefCell<MonitorTls> = const {
        RefCell::new(MonitorTls {
            session: 0,
            dirty: false,
            last_was_block: false,
            state: None,
            refresh_queued: None,
        })
    };
}

unsafe extern "system" fn session_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_WTSSESSION_CHANGE {
        let event = wparam.0 as u32;
        let event_session = lparam.0 as u32;
        MONITOR_TLS.with(|tls| {
            let mut tls = tls.borrow_mut();
            if event_session == tls.session {
                let block = is_immediate_block_notification(event);
                // Fail closed immediately on lock/disconnect/logoff before the
                // background loop runs its confirming WTS query.
                if block && let Some(state) = &tls.state {
                    state.store(SESSION_BLOCKED, Ordering::Release);
                }
                tls.last_was_block = block;
                tls.dirty = true;
            }
        });
        return LRESULT(0);
    }
    if message == WM_REFRESH_SESSION {
        MONITOR_TLS.with(|tls| {
            let mut tls = tls.borrow_mut();
            if let Some(queued) = &tls.refresh_queued {
                queued.store(false, Ordering::Release);
            }
            tls.last_was_block = false;
            tls.dirty = true;
        });
        return LRESULT(0);
    }
    if message == WM_CLOSE {
        return LRESULT(0);
    }
    // SAFETY: Forward all unhandled messages with their original arguments.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct SessionMonitor {
    session: u32,
    state: Arc<AtomicU8>,
    hwnd_raw: usize,
    refresh_queued: Arc<AtomicBool>,
}

impl SessionMonitor {
    fn request_async_refresh(&self) {
        if !self.refresh_queued.swap(true, Ordering::AcqRel) {
            // SAFETY: `hwnd_raw` is the live monitor message window owned by
            // the background daemon thread; `PostMessageW` is non-blocking.
            let posted = unsafe {
                PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_REFRESH_SESSION,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
            if posted.is_err() {
                self.refresh_queued.store(false, Ordering::Release);
            }
        }
    }
}

static SESSION_MONITOR: OnceLock<Option<SessionMonitor>> = OnceLock::new();

fn session_monitor(session: u32) -> Option<&'static SessionMonitor> {
    SESSION_MONITOR
        .get_or_init(|| start_session_monitor(session))
        .as_ref()
        .filter(|monitor| monitor.session == session)
}

fn start_session_monitor(session: u32) -> Option<SessionMonitor> {
    let state = Arc::new(AtomicU8::new(SESSION_BLOCKED));
    let refresh_queued = Arc::new(AtomicBool::new(false));
    let thread_state = Arc::clone(&state);
    let thread_queued = Arc::clone(&refresh_queued);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<usize>>(1);
    let spawned = std::thread::Builder::new()
        .name("anyremote-wts-desktop-monitor".into())
        .spawn(move || run_session_monitor(session, thread_state, thread_queued, ready_tx));
    if spawned.is_err() {
        return None;
    }
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Some(hwnd_raw)) => Some(SessionMonitor {
            session,
            state,
            hwnd_raw,
            refresh_queued,
        }),
        _ => None,
    }
}

fn run_session_monitor(
    session: u32,
    state: Arc<AtomicU8>,
    refresh_queued: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Option<usize>>,
) {
    MONITOR_TLS.with(|tls| {
        let mut tls = tls.borrow_mut();
        tls.session = session;
        tls.dirty = false;
        tls.last_was_block = false;
        tls.state = Some(Arc::clone(&state));
        tls.refresh_queued = Some(Arc::clone(&refresh_queued));
    });

    let class_name: Vec<u16> = format!(
        "AnyRemote.WindowsControl.SessionMonitor.{}",
        std::process::id()
    )
    .encode_utf16()
    .chain(Some(0))
    .collect();
    let definition = WNDCLASSW {
        lpfnWndProc: Some(session_window_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: Class name and static window_proc stay valid for this thread's lifetime.
    unsafe {
        let _ = RegisterClassW(&definition);
    }

    // SAFETY: Hidden message-only window owned exclusively by this monitor thread.
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }) else {
        let _ = ready.send(None);
        return;
    };

    // SAFETY: `hwnd` belongs to this thread and remains alive until cleanup below.
    if unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_err() {
        // SAFETY: `hwnd` was created on this thread and has no active registration.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready.send(None);
        return;
    }

    let initial_unlocked = match query_wts_session_unlocked(session) {
        Ok(unlocked) => unlocked,
        Err(_) => {
            // SAFETY: Unregister and destroy our own monitor window on setup error.
            unsafe {
                let _ = WTSUnRegisterSessionNotification(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            let _ = ready.send(None);
            return;
        }
    };
    let initial_raced = MONITOR_TLS.with(|tls| tls.borrow().dirty);
    if initial_unlocked && !initial_raced {
        state.store(SESSION_ACTIVE_UNLOCKED, Ordering::Release);
    } else {
        state.store(SESSION_BLOCKED, Ordering::Release);
    }
    if ready.send(Some(hwnd.0 as usize)).is_err() {
        // SAFETY: Unregister and destroy our own monitor window if caller abandoned wait.
        unsafe {
            let _ = WTSUnRegisterSessionNotification(hwnd);
            let _ = DestroyWindow(hwnd);
        }
        return;
    }

    let mut retry_stage: Option<usize> = None;
    loop {
        if !MONITOR_TLS.with(|tls| tls.borrow().dirty) {
            if let Some(stage) = retry_stage {
                let delay_ms = SETTLE_RETRY_DELAYS_MS[stage];
                // SAFETY: Bounded settle wait on this thread's own message queue.
                let waited = unsafe {
                    MsgWaitForMultipleObjectsEx(None, delay_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                };
                if waited == WAIT_TIMEOUT {
                    MONITOR_TLS.with(|tls| {
                        let mut tls = tls.borrow_mut();
                        tls.last_was_block = false;
                        tls.dirty = true;
                    });
                }
            } else {
                let mut msg = MSG::default();
                // SAFETY: Purely event-driven wait for WM_WTSSESSION_CHANGE / WM_REFRESH_SESSION.
                let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if got.0 <= 0 {
                    state.store(SESSION_BLOCKED, Ordering::Release);
                    break;
                }
                // SAFETY: Dispatch queued message belonging to this monitor thread.
                unsafe {
                    DispatchMessageW(&msg);
                }
            }
        }
        let mut msg = MSG::default();
        // SAFETY: Drain coalesced messages on this thread before querying WTS once.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                state.store(SESSION_BLOCKED, Ordering::Release);
                // SAFETY: Unregister and destroy our own monitor window before exit.
                unsafe {
                    let _ = WTSUnRegisterSessionNotification(hwnd);
                    let _ = DestroyWindow(hwnd);
                }
                return;
            }
            // SAFETY: Dispatch queued message belonging to this monitor thread.
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        let (was_dirty, last_was_block) = MONITOR_TLS.with(|tls| {
            let mut tls = tls.borrow_mut();
            let was_dirty = std::mem::replace(&mut tls.dirty, false);
            (was_dirty, tls.last_was_block)
        });
        if was_dirty {
            match query_wts_session_unlocked(session) {
                Ok(true) => {
                    let raced = MONITOR_TLS.with(|tls| tls.borrow().dirty);
                    if !raced {
                        state.store(SESSION_ACTIVE_UNLOCKED, Ordering::Release);
                        retry_stage = None;
                    }
                }
                Ok(false) => {
                    state.store(SESSION_BLOCKED, Ordering::Release);
                    let raced = MONITOR_TLS.with(|tls| tls.borrow().dirty);
                    if !raced {
                        retry_stage = if last_was_block {
                            None
                        } else {
                            next_settle_retry_stage(retry_stage)
                        };
                    }
                }
                Err(_) => {
                    state.store(SESSION_BLOCKED, Ordering::Release);
                    let raced = MONITOR_TLS.with(|tls| tls.borrow().dirty);
                    if !raced {
                        retry_stage = next_settle_retry_stage(retry_stage);
                    }
                }
            }
        }
    }

    // SAFETY: Unregister and destroy our own monitor window before exit.
    unsafe {
        let _ = WTSUnRegisterSessionNotification(hwnd);
        let _ = DestroyWindow(hwnd);
    }
}

impl Desktop {
    pub(crate) fn current() -> Result<Self, Error> {
        let value = Self::observe()?;
        // Input into security desktops is deliberately outside this library's contract.
        if !value.station.eq_ignore_ascii_case("WinSta0")
            || !value.name.eq_ignore_ascii_case("Default")
        {
            return Err(Error::WrongDesktop);
        }
        Ok(value)
    }

    pub(crate) fn observe() -> Result<Self, Error> {
        let mut session = 0;
        // SAFETY: Queries for the calling process/thread, with valid output storage.
        let (station, desktop) = unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session)
                .map_err(|e| Error::native("ProcessIdToSessionId", e))?;
            (
                GetProcessWindowStation()
                    .map_err(|e| Error::native("GetProcessWindowStation", e))?,
                GetThreadDesktop(GetCurrentThreadId())
                    .map_err(|e| Error::native("GetThreadDesktop", e))?,
            )
        };
        Ok(Self {
            session,
            station: object_name(HANDLE(station.0))?,
            name: object_name(HANDLE(desktop.0))?,
        })
    }

    pub(crate) fn ensure_active(&self) -> Result<(), Error> {
        if &Self::current()? != self {
            return Err(Error::WrongDesktop);
        }
        // SAFETY: Read-only access to the current input desktop; closed below.
        let input =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
                .map_err(|e| Error::native("OpenInputDesktop", e))?;
        let name = object_name(HANDLE(input.0));
        // SAFETY: This function owns the OpenInputDesktop result.
        unsafe {
            let _ = CloseDesktop(input);
        }
        if name? != self.name {
            return Err(Error::WrongDesktop);
        }
        let valid = if let Some(monitor) = session_monitor(self.session) {
            if monitor.state.load(Ordering::Acquire) == SESSION_ACTIVE_UNLOCKED {
                true
            } else {
                // `OpenInputDesktop` already confirmed `Default` is active;
                // poke the background monitor so a transient WTS RPC glitch
                // or unlock settle lag heals asynchronously without blocking
                // this actor thread.
                monitor.request_async_refresh();
                false
            }
        } else {
            query_wts_session_unlocked(self.session)?
        };
        if valid {
            Ok(())
        } else {
            Err(Error::WrongDesktop)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn immediate_block_notifications_cover_lock_disconnect_and_logoff() {
        for event in [
            WTS_SESSION_LOCK,
            WTS_CONSOLE_DISCONNECT,
            WTS_REMOTE_DISCONNECT,
            WTS_SESSION_LOGOFF,
        ] {
            assert!(is_immediate_block_notification(event));
        }
        for event in [
            WTS_SESSION_UNLOCK,
            WTS_CONSOLE_CONNECT,
            WTS_REMOTE_CONNECT,
            WTS_SESSION_LOGON,
        ] {
            assert!(!is_immediate_block_notification(event));
        }
        assert_eq!(next_settle_retry_stage(None), Some(0));
        assert_eq!(next_settle_retry_stage(Some(0)), Some(1));
        assert_eq!(next_settle_retry_stage(Some(1)), Some(2));
        assert_eq!(next_settle_retry_stage(Some(2)), None);
    }

    #[test]
    fn ensure_active_matches_direct_wts_query_without_per_packet_rpc() {
        let Ok(desktop) = Desktop::current() else {
            return;
        };
        let expected = query_wts_session_unlocked(desktop.session).unwrap();
        // Prime lazy monitor once before timing repeated calls.
        let first = desktop.ensure_active();
        assert_eq!(first.is_ok(), expected);

        let started = Instant::now();
        for _ in 0..100 {
            assert_eq!(desktop.ensure_active().is_ok(), expected);
        }
        // 100 kernel + atomic checks should stay far below a single WTS RPC stall.
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "repeated ensure_active took {:?}",
            started.elapsed()
        );
    }
}
