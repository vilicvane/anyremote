//! A message thread for change notifications and shared input invalidation.

use crate::{
    Error,
    window::{OwnedHandle, Shared},
};
use std::{
    cell::RefCell,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use windows::Win32::{
    Foundation::{HWND, WAIT_OBJECT_0},
    System::{
        StationsAndDesktops::SetThreadDesktop,
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::*,
    },
};

thread_local! {
    static CONTEXT: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    thread: u32,
    time: u32,
) {
    // Clone and release the TLS borrow before touching shared state. The callback
    // calls neither native query APIs nor application code and does not queue allocations.
    let shared = CONTEXT.with(|context| context.borrow().clone());
    if let Some(shared) = shared {
        let hint = crate::input::system_drag::witness::Event {
            kind: event,
            hwnd: hwnd.0 as usize,
            object,
            child,
            thread,
            time,
        };
        let drag = shared.drag.record(hint);
        let visual = shared.drag_visual.record(hint);
        if let Some((target, global)) = event_scope(event, hwnd.0 as usize, object, child) {
            shared.observe_event(target, global, event);
        } else if drag || visual {
            // Advance the consumable observer revision without touching any
            // window's input/layout revision. Reading/defer never self-wakes.
            shared.observe(0, false);
        }
    }
}

unsafe extern "system" fn submitted_start<const VISUAL: bool>(
    hook: HWINEVENTHOOK,
    kind: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    thread: u32,
    time: u32,
) {
    let shared = CONTEXT.with(|context| context.borrow().clone());
    if let Some(shared) = shared {
        let event = crate::input::system_drag::witness::Event {
            kind,
            hwnd: hwnd.0 as usize,
            object,
            child,
            thread,
            time,
        };
        let registry = if VISUAL {
            &shared.drag_visual
        } else {
            &shared.drag
        };
        if registry.confirm_start(hook, event) {
            shared.observe(0, false);
        }
    }
}

pub(crate) fn event_scope(
    event: u32,
    hwnd: usize,
    object: i32,
    child: i32,
) -> Option<(usize, bool)> {
    if matches!(
        event,
        EVENT_OBJECT_DRAGSTART
            | EVENT_OBJECT_DRAGENTER
            | EVENT_OBJECT_DRAGLEAVE
            | EVENT_OBJECT_DRAGCANCEL
            | EVENT_OBJECT_DRAGCOMPLETE
            | EVENT_OBJECT_DRAGDROPPED
    ) {
        // Only an armed witness consumes drag lifecycle hints. An accessible
        // object's drag state does not itself change the captured image layout.
        return None;
    }
    if matches!(
        event,
        EVENT_SYSTEM_CAPTURESTART
            | EVENT_SYSTEM_CAPTUREEND
            | EVENT_SYSTEM_MENUSTART
            | EVENT_SYSTEM_MENUEND
            | EVENT_SYSTEM_MENUPOPUPSTART
            | EVENT_SYSTEM_MENUPOPUPEND
    ) {
        // Capture/menu mode changes are discovery hints, not new geometry.
        // Pointer delivery checks native capture ownership live; do not expire
        // the frame supporting a gesture merely because it started capture.
        return Some((0, false));
    }
    let global = matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH);
    if global || (object == OBJID_WINDOW.0 && child == 0 && hwnd != 0) {
        Some((hwnd, global))
    } else {
        None
    }
}

struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    fn install() -> Result<Self, Error> {
        let mut hooks = Self(Vec::new());
        for kind in [
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_REORDER,
            EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_PARENTCHANGE,
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            EVENT_OBJECT_FOCUS,
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_CAPTURESTART,
            EVENT_SYSTEM_CAPTUREEND,
            EVENT_SYSTEM_MENUSTART,
            EVENT_SYSTEM_MENUEND,
            EVENT_SYSTEM_MENUPOPUPSTART,
            EVENT_SYSTEM_MENUPOPUPEND,
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_MOVESIZESTART,
            EVENT_SYSTEM_MOVESIZEEND,
            EVENT_OBJECT_DRAGSTART,
            EVENT_OBJECT_DRAGENTER,
            EVENT_OBJECT_DRAGLEAVE,
            EVENT_OBJECT_DRAGCANCEL,
            EVENT_OBJECT_DRAGCOMPLETE,
            EVENT_OBJECT_DRAGDROPPED,
        ] {
            // SAFETY: Callback is static, executes on this message thread and has
            // TLS state installed until after all hooks have been removed.
            let hook = unsafe {
                SetWinEventHook(kind, kind, None, Some(event), 0, 0, WINEVENT_OUTOFCONTEXT)
            };
            if hook.0.is_null() {
                return Err(Error::native(
                    "register window event observer",
                    windows::core::Error::from_thread(),
                ));
            }
            hooks.0.push(hook);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            // SAFETY: The hook was installed by this same thread and is removed once.
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    }
}

pub(crate) struct Observer {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

struct Exit(Arc<Shared>);
impl Drop for Exit {
    fn drop(&mut self) {
        self.0.finish(thread::panicking());
    }
}

impl Observer {
    pub(crate) fn start(shared: Arc<Shared>) -> Result<Self, Error> {
        // SAFETY: Creates an unnamed manual-reset event owned by the wrapper.
        let stop = Arc::new(OwnedHandle(
            unsafe { CreateEventW(None, true, false, None) }
                .map_err(|e| Error::native("create observer stop event", e))?,
        ));
        let thread_stop = stop.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("anyremote-window-events".into())
            .spawn(move || {
                let _exit = Exit(shared.clone());
                // SAFETY: This fresh thread has no UI objects or hooks yet. Shared
                // retains the opened caller desktop until after this thread exits.
                if let Err(error) = unsafe { SetThreadDesktop(shared.desktop.0) } {
                    let _ = ready.send(Err(Error::native("attach observer desktop", error)));
                    return;
                }
                CONTEXT.with(|context| context.replace(Some(shared.clone())));
                let mut initial_message = MSG::default();
                // SAFETY: The writable MSG is valid. This creates the thread queue
                // before initialization is acknowledged and leaves queued messages intact.
                let _ = unsafe { PeekMessageW(&mut initial_message, None, 0, 0, PM_NOREMOVE) };
                let hooks = match Hooks::install() {
                    Ok(hooks) => hooks,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        CONTEXT.with(|context| context.replace(None));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok() {
                    use crate::input::system_drag::witness::after_submit::Subscription;
                    let mut input = Subscription::default();
                    let mut visual = Subscription::default();
                    'messages: loop {
                        // SAFETY: The retained stop event is live. The message wake
                        // keeps WinEvent delivery active without polling timers.
                        let wake = unsafe {
                            MsgWaitForMultipleObjectsEx(
                                Some(&[thread_stop.0, shared.submitted_hooks_changed.0]),
                                INFINITE,
                                QS_ALLINPUT,
                                MWMO_INPUTAVAILABLE,
                            )
                        };
                        if wake == WAIT_OBJECT_0 {
                            break;
                        }
                        if wake.0 == WAIT_OBJECT_0.0 + 1 {
                            input.refresh(&shared.drag, Some(submitted_start::<false>));
                            visual.refresh(&shared.drag_visual, Some(submitted_start::<true>));
                            continue;
                        }
                        if wake.0 != WAIT_OBJECT_0.0 + 2 {
                            shared.finish(true);
                            break;
                        }
                        let mut message = MSG::default();
                        // SAFETY: message is a valid writable MSG for this thread's queue.
                        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool()
                        {
                            // SAFETY: Event remains owned by thread_stop throughout the loop.
                            if unsafe { WaitForSingleObject(thread_stop.0, 0) } == WAIT_OBJECT_0 {
                                break 'messages;
                            }
                            if message.message == WM_QUIT {
                                break 'messages;
                            }
                            // SAFETY: Dispatches a message taken from this thread's queue.
                            unsafe {
                                DispatchMessageW(&message);
                            }
                        }
                    }
                }
                drop(hooks);
                CONTEXT.with(|context| context.replace(None));
            })
            .map_err(|e| Error::io("spawn window observer", e))?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                thread: Some(thread),
            }),
            result => {
                // SAFETY: stop is still a live owned event even if initialization failed.
                unsafe {
                    let _ = SetEvent(stop.0);
                }
                let _ = thread.join();
                match result {
                    Ok(Err(error)) => Err(error),
                    _ => Err(Error::ObservationLost),
                }
            }
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: The stop event remains live until after joining the worker.
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
