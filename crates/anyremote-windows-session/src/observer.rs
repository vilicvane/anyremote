use crate::{Error, Session, SessionCauses, SessionChange, SessionSnapshot, native};
use std::{
    cell::RefCell,
    os::windows::io::{AsRawHandle, OwnedHandle},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, RemoteDesktop::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, w},
};

#[derive(Default)]
struct Pending {
    target: u32,
    dirty: bool,
    causes: SessionCauses,
}
thread_local! { static PENDING: RefCell<Pending> = RefCell::new(Pending::default()); }

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_WTSSESSION_CHANGE {
        PENDING.with(|pending| {
            let mut pending = pending.borrow_mut();
            if lparam.0 as u32 == pending.target {
                pending.dirty = true;
                pending.causes.merge(notification(wparam.0 as u32));
            } else if matches!(
                wparam.0 as u32,
                WTS_CONSOLE_CONNECT | WTS_CONSOLE_DISCONNECT
            ) {
                // Another session's console transition can change the global
                // console destination. Other unrelated session hints do not
                // invalidate this target's cached authorization facts.
                pending.dirty = true;
            }
        });
        return LRESULT(0);
    }
    if message == WM_CLOSE {
        return LRESULT(0);
    }
    // SAFETY: All unhandled messages are forwarded with their original arguments.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn notification(event: u32) -> SessionCauses {
    let mut cause = SessionCauses::default();
    match event {
        WTS_CONSOLE_CONNECT => cause.console_connect = true,
        WTS_CONSOLE_DISCONNECT => cause.console_disconnect = true,
        WTS_REMOTE_CONNECT => cause.remote_connect = true,
        WTS_REMOTE_DISCONNECT => cause.remote_disconnect = true,
        WTS_SESSION_LOGON => cause.logon = true,
        WTS_SESSION_LOGOFF => cause.logoff = true,
        WTS_SESSION_LOCK => cause.lock = true,
        WTS_SESSION_UNLOCK => cause.unlock = true,
        _ => cause.other = true,
    }
    cause
}

struct State {
    current: Option<SessionSnapshot>,
    refreshing: bool,
    signaled: bool,
    revision: u64,
    pending: Option<SessionChange>,
    failure: Option<Error>,
}
struct Shared {
    state: Mutex<State>,
    event: OwnedHandle,
    stop: OwnedHandle,
}

impl Shared {
    fn publish(&self, snapshot: SessionSnapshot, mut causes: SessionCauses) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.failure.is_some() {
            return;
        }
        let was_refreshing = std::mem::replace(&mut state.refreshing, false);
        if let Some(previous) = &state.current {
            causes.console_changed |= previous.console_session_id != snapshot.console_session_id;
            causes.local_takeover |=
                snapshot.is_console() && (!previous.is_console() || causes.console_connect);
            if !was_refreshing && previous == &snapshot && causes == SessionCauses::default() {
                return;
            }
        }
        let Some(revision) = state.revision.checked_add(1) else {
            state.failure = Some(Error::InvalidData("observer revision exhausted"));
            self.signal(&mut state);
            return;
        };
        state.revision = revision;
        state.current = Some(snapshot.clone());
        if let Some(pending) = &state.pending {
            causes.merge(pending.causes);
        }
        state.pending = Some(SessionChange {
            revision,
            snapshot,
            causes,
        });
        self.signal(&mut state);
    }
    fn fail(&self, error: Error) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.failure.is_none() {
            state.failure = Some(error);
        }
        state.pending = None;
        self.signal(&mut state);
    }
    fn refreshing(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.failure.is_none() {
            state.refreshing = true;
            self.signal(&mut state);
        }
    }
    fn signal(&self, state: &mut State) {
        state.signaled = true;
        // SAFETY: Shared retains the event for all users and worker operations.
        unsafe {
            let _ = SetEvent(native::handle(&self.event));
        }
    }
    fn stop(&self) {
        self.fail(Error::Closed);
        // SAFETY: Shared retains the stop event until the worker has exited.
        unsafe {
            let _ = SetEvent(native::handle(&self.stop));
        }
    }
}

fn event(manual: bool) -> Result<OwnedHandle, Error> {
    // SAFETY: Creates an unnamed event with no inherited handle or custom security data.
    unsafe { CreateEventW(None, manual, false, None) }
        .map(native::own)
        .map_err(|e| Error::native("create session observer event", e))
}

/// A dedicated WTS notification thread with one coalesced output slot.
/// `current`, `try_recv`, `revision` and `event` never query WTS or wait for RPC.
///
/// The manual-reset event stays signaled until `try_recv` consumes the slot. One
/// consumer must drain it. `StateChanged` invalidates cached facts while a query
/// is in flight; consuming it resets the event and the next result signals again.
/// Terminal errors are sticky and keep the event signaled;
/// stop using the observer after an error. There is no automatic restart.
///
/// Drop signals the worker to stop but never joins a potentially blocked native
/// query. A blocked worker retains its own handles until Windows returns. Use
/// `shutdown` for bounded exit confirmation; applications requiring guaranteed
/// process-resource reclamation must isolate their native coordinator process.
pub struct SessionObserver {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}
impl SessionObserver {
    pub(crate) fn new(session: Session) -> Result<Self, Error> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                current: None,
                refreshing: false,
                signaled: false,
                revision: 0,
                pending: None,
                failure: None,
            }),
            event: event(true)?,
            stop: event(true)?,
        });
        let (ready, startup) = mpsc::sync_channel(1);
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name("anyremote-session-events".into())
            .spawn(move || {
                struct Finished(Arc<Shared>);
                impl Drop for Finished {
                    fn drop(&mut self) {
                        self.0.fail(Error::Closed);
                    }
                }
                let _finished = Finished(worker.clone());
                if let Err(error) = run(&session, &worker, &ready) {
                    let _ = ready.try_send(Err(error.clone()));
                    worker.fail(error);
                }
            })
            .map_err(|e| Error::io("spawn session observer", e))?;
        let observer = Self {
            shared,
            thread: Some(thread),
        };
        // Initialization is explicitly synchronous. The native registration and
        // initial query may block; this wait is never used by subsequent reads.
        startup.recv().map_err(|_| Error::Closed)??;
        Ok(observer)
    }

    /// Borrow the manual-reset change event; do not close or reset it. Its lifetime
    /// ends when this observer is dropped, so remove it from waits before dropping.
    pub fn event(&self) -> HANDLE {
        native::handle(&self.shared.event)
    }

    /// Read the latest cached verified snapshot without native calls or consuming
    /// a change. Returns transient `StateChanged` during native refresh and the
    /// sticky worker error after observation has failed.
    pub fn current(&self) -> Result<SessionSnapshot, Error> {
        let state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        if state.refreshing {
            return Err(Error::StateChanged);
        }
        state.current.clone().ok_or(Error::Closed)
    }

    /// Latest local revision, without blocking on native calls.
    pub fn revision(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .revision
    }

    /// Consume the newest snapshot and all accumulated causes. This is nonblocking
    /// except for a short internal mutex. Reset is serialized with publication.
    pub fn try_recv(&self) -> Result<Option<SessionChange>, Error> {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        if state.signaled {
            // SAFETY: The event remains live and publication holds this same mutex,
            // so a concurrent update cannot be erased by resetting the event here.
            unsafe { ResetEvent(self.event()) }
                .map_err(|e| Error::native("reset session observer event", e))?;
            state.signaled = false;
        }
        if state.refreshing {
            return Err(Error::StateChanged);
        }
        Ok(state.pending.take())
    }

    /// Request shutdown without joining or performing native session mutations.
    pub fn stop(&self) {
        self.shared.stop();
    }

    /// Request shutdown and wait at most `timeout` for worker exit. Timeout does
    /// not cancel an in-flight WTS RPC; a subsequent call can confirm later exit.
    /// Never connects, locks, unlocks or disconnects the user's session.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), Error> {
        self.stop();
        let Some(thread) = &self.thread else {
            return Ok(());
        };
        // SAFETY: The JoinHandle retains this actual native thread handle. Waiting
        // for thread exit, rather than a near-exit event, makes the final join bounded.
        let result =
            unsafe { WaitForSingleObject(HANDLE(thread.as_raw_handle()), wait_millis(timeout)) };
        if result == WAIT_TIMEOUT {
            return Err(Error::Timeout);
        }
        if result != WAIT_OBJECT_0 {
            return Err(Error::native(
                "wait for session observer exit",
                windows::core::Error::from_thread(),
            ));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        Ok(())
    }
}
impl Drop for SessionObserver {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn wait_millis(timeout: Duration) -> u32 {
    timeout
        .as_millis()
        .saturating_add(u128::from(
            !timeout.subsec_nanos().is_multiple_of(1_000_000),
        ))
        .min(u128::from(INFINITE - 1)) as u32
}

struct Window {
    hwnd: HWND,
    class: Vec<u16>,
    instance: windows::Win32::Foundation::HINSTANCE,
}
impl Window {
    fn new() -> Result<Self, Error> {
        // SAFETY: Obtains the current executable's borrowed module handle.
        let instance = unsafe { GetModuleHandleW(None) }
            .map_err(|e| Error::native("get observer module", e))?
            .into();
        // SAFETY: Current thread ID is always valid and unique while this class lives.
        let id = unsafe { GetCurrentThreadId() };
        let class = native::wide(std::ffi::OsStr::new(&format!(
            "AnyRemote.SessionObserver.8151946a.{id}"
        )))?;
        let definition = WNDCLASSW {
            hInstance: instance,
            lpszClassName: PCWSTR(class.as_ptr()),
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        // SAFETY: Class name and callback remain valid through window destruction.
        if unsafe { RegisterClassW(&definition) } == 0 {
            return Err(Error::native(
                "register observer window class",
                windows::core::Error::from_thread(),
            ));
        }
        // SAFETY: A hidden message-only window on this dedicated thread; no user callbacks.
        let result = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )
        };
        let hwnd = match result {
            Ok(hwnd) => hwnd,
            Err(error) => {
                // SAFETY: No window was created, so the freshly registered class is unused.
                unsafe {
                    let _ = UnregisterClassW(PCWSTR(class.as_ptr()), Some(instance));
                }
                return Err(Error::native("create session observer window", error));
            }
        };
        let window = Self {
            hwnd,
            class,
            instance,
        };
        // SAFETY: Window belongs to this thread and stays live until unregister in Drop.
        unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_ALL_SESSIONS) }
            .map_err(|e| Error::native("register WTS session notifications", e))?;
        Ok(window)
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: All objects were created on this same thread and are cleaned once.
        unsafe {
            let _ = WTSUnRegisterSessionNotification(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(PCWSTR(self.class.as_ptr()), Some(self.instance));
        }
    }
}

fn run(
    session: &Session,
    shared: &Shared,
    ready: &mpsc::SyncSender<Result<(), Error>>,
) -> Result<(), Error> {
    PENDING.with(|pending| pending.borrow_mut().target = session.id());
    let _window = Window::new()?;
    shared.publish(
        session.read()?,
        SessionCauses {
            initial: true,
            ..Default::default()
        },
    );
    if ready.send(Ok(())).is_err() {
        return Ok(());
    }
    loop {
        // A synchronous native call may dispatch a sent message reentrantly.
        // That hint has already left the OS queue, so never wait while TLS holds it.
        if !PENDING.with(|pending| pending.borrow().dirty) {
            // SAFETY: Stop remains live and this thread owns the notification message queue.
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&[native::handle(&shared.stop)]),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if result == WAIT_OBJECT_0 {
                return Ok(());
            }
            if result.0 != WAIT_OBJECT_0.0 + 1 {
                return Err(Error::native(
                    "wait for WTS session notification",
                    windows::core::Error::from_thread(),
                ));
            }
        }
        let mut message = MSG::default();
        // Limit each drain so continuous unrelated messages cannot prevent stop/query.
        for _ in 0..256 {
            // SAFETY: Stop is live; zero timeout is a nonblocking cancellation check.
            if unsafe { WaitForSingleObject(native::handle(&shared.stop), 0) } == WAIT_OBJECT_0 {
                return Ok(());
            }
            // SAFETY: message is writable and this removes only this thread's messages.
            if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                break;
            }
            if message.message == WM_QUIT {
                return Err(Error::Closed);
            }
            // SAFETY: Dispatches the message just removed from the queue.
            unsafe {
                DispatchMessageW(&message);
            }
        }
        let pending = PENDING.with(|pending| {
            let mut pending = pending.borrow_mut();
            let result = (pending.dirty, std::mem::take(&mut pending.causes));
            pending.dirty = false;
            result
        });
        if pending.0 {
            // Invalidate the cache before a potentially blocking native RPC.
            // Consumers must not continue remote input under pre-notification facts.
            shared.refreshing();
            let snapshot = session.read()?;
            let changed_again = PENDING.with(|next| {
                let mut next = next.borrow_mut();
                if next.dirty {
                    next.causes.merge(pending.1);
                }
                next.dirty
            });
            if !changed_again {
                shared.publish(snapshot, pending.1);
            }
        }
    }
}

#[cfg(test)]
#[path = "observer_tests.rs"]
mod tests;
