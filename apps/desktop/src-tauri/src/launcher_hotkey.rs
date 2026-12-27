//! A process-scoped Win+R override. Windows reserves Win chords for the Shell,
//! so RegisterHotKey is not a reliable replacement for the Run shortcut.
//!
//! Only R events belonging to plain Win+R are consumed. Modifier events always
//! pass through, including during shutdown, so this code never owns a held Win
//! key. The hook runs on its own message thread and posts bounded UI work.
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};
use tauri::AppHandle;
use windows::Win32::{
    Foundation::{HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, GetCurrentThreadId, INFINITE, SetEvent},
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
            SendInput, VIRTUAL_KEY, VK_CONTROL, VK_DOWN, VK_LCONTROL, VK_LEFT, VK_LWIN, VK_MENU,
            VK_R, VK_RCONTROL, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_UP,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetClassNameW, GetForegroundWindow,
            GetWindowThreadProcessId, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
            MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
            PostThreadMessageW, QS_ALLINPUT, SetWindowsHookExW, UnhookWindowsHookEx,
            WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

const ACTIVATE: u32 = WM_APP + 1;
const FLUSH_TRACE: u32 = WM_APP + 2;
pub(super) const MASK_TAG: usize = 0x4152_5749;
pub(super) static INSTALLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct WinTrace {
    time: u32,
    msg: u32,
    vk: u32,
    flags: u32,
    extra: usize,
    mods: u8,
    fg: isize,
}

thread_local! {
    static KEY: Cell<KeyState> = const { Cell::new(KeyState::new(false)) };
    static THREAD_ID: Cell<u32> = const { Cell::new(0) };
    static POSTED: Cell<bool> = const { Cell::new(false) };
    static MASK_RELEASE_PENDING: Cell<bool> = const { Cell::new(false) };
    static LAST_WIN_TRACE_MS: Cell<Option<u32>> = const { Cell::new(None) };
    static TRACE_POSTED: Cell<bool> = const { Cell::new(false) };
    static WIN_TRACE: RefCell<VecDeque<WinTrace>> = const { RefCell::new(VecDeque::new()) };
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Decision {
    Pass,
    Suppress,
    Capture,
    Activate,
}

#[derive(Clone, Copy)]
struct KeyState {
    down: bool,
    captured: bool,
}

impl KeyState {
    const fn new(down: bool) -> Self {
        Self {
            down,
            captured: false,
        }
    }

    fn handle(&mut self, down: bool, plain_win: bool) -> Decision {
        if !down {
            let captured = self.captured;
            *self = Self::new(false);
            return if captured {
                Decision::Activate
            } else {
                Decision::Pass
            };
        }
        if self.down {
            return if self.captured {
                Decision::Suppress
            } else {
                Decision::Pass
            };
        }
        self.down = true;
        self.captured = plain_win;
        if plain_win {
            Decision::Capture
        } else {
            Decision::Pass
        }
    }
}

pub(super) struct Shortcut {
    stop_event: Arc<OwnedHandle>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Shortcut {
    pub(super) fn start(app: AppHandle) -> Result<Self, String> {
        let (ready, receive) = mpsc::sync_channel(1);
        // SAFETY: an unnamed manual-reset event has no shared namespace or
        // borrowed security attributes. OwnedHandle adopts the new HANDLE.
        let stop_event = Arc::new(unsafe {
            OwnedHandle::from_raw_handle(
                CreateEventW(None, true, false, None)
                    .map_err(|error| error.to_string())?
                    .0,
            )
        });
        let worker_stop_event = stop_event.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = stopping.clone();
        let thread = thread::Builder::new()
            .name("launcher-shortcut".into())
            .spawn(move || {
                let setup = Hook::install();
                let hook = match setup {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                INSTALLED.store(true, Ordering::Release);
                if ready.send(Ok(())).is_err() {
                    return;
                }
                let pending = Arc::new(AtomicBool::new(false));
                let mut message = MSG::default();
                'messages: while !worker_stopping.load(Ordering::Acquire) {
                    // SAFETY: the Arc owns this event for the entire wait. The
                    // message-aware wait also wakes for low-level hook delivery.
                    let received = unsafe {
                        MsgWaitForMultipleObjectsEx(
                            Some(&[HANDLE(worker_stop_event.as_raw_handle())]),
                            INFINITE,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        )
                    };
                    if received == WAIT_OBJECT_0 {
                        break;
                    }
                    if received.0 != WAIT_OBJECT_0.0 + 1 {
                        diagnostic!(
                            "Launcher shortcut message wait failed: {}",
                            windows::core::Error::from_thread()
                        );
                        break;
                    }
                    // SAFETY: this thread owns the queue and initialized MSG.
                    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                        if message.message == WM_QUIT || worker_stopping.load(Ordering::Acquire) {
                            break 'messages;
                        }
                        if message.message == FLUSH_TRACE {
                            TRACE_POSTED.set(false);
                            flush_win_trace();
                        } else if message.message == ACTIVATE {
                            POSTED.set(false);
                            if !pending.swap(true, Ordering::AcqRel) {
                                let owned = app.clone();
                                let pending = pending.clone();
                                let stopping = worker_stopping.clone();
                                if let Err(error) = app.run_on_main_thread(move || {
                                    if !stopping.load(Ordering::Acquire) {
                                        super::show_or_report(&owned);
                                    }
                                    pending.store(false, Ordering::Release);
                                }) {
                                    diagnostic!("Cannot dispatch launcher shortcut: {error}");
                                    break 'messages;
                                }
                            }
                        } else {
                            // SAFETY: forward the initialized message as retrieved.
                            unsafe { DispatchMessageW(&message) };
                        }
                    }
                }
                drop(hook);
                if !worker_stopping.load(Ordering::Acquire) {
                    let owned = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        super::report_shortcut_unavailable(&owned);
                    });
                }
            })
            .map_err(|error| error.to_string())?;
        match receive.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_event,
                stopping,
                thread: Some(thread),
            }),
            result => {
                let _ = thread.join();
                Err(match result {
                    Ok(Err(error)) => error,
                    _ => "快捷键线程未能启动。".into(),
                })
            }
        }
    }
}

impl Drop for Shortcut {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        // SAFETY: the owned event remains valid even if the message thread has
        // already exited. Signaling cannot target a recycled thread ID or fail
        // because a Windows message queue has reached its capacity.
        unsafe {
            let _ = SetEvent(HANDLE(self.stop_event.as_raw_handle()));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Hook(HHOOK);

impl Hook {
    fn install() -> Result<Self, String> {
        // SAFETY: this dedicated thread keeps pumping messages until Hook drops;
        // callback is static and uses only thread-local data. GetModuleHandleW
        // borrows the current executable module, which outlives the hook.
        unsafe {
            let mut message = MSG::default();
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
            THREAD_ID.set(GetCurrentThreadId());
            KEY.set(KeyState::new(is_down(VK_R)));
            let module = GetModuleHandleW(None).map_err(|error| error.to_string())?;
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(module.into()), 0)
                .map(Self)
                .map_err(|error| format!("无法启用 Win+R 快捷键：{error}"))
        }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        INSTALLED.store(false, Ordering::Release);
        if !release_pending_mask() {
            diagnostic!("Cannot release the launcher shortcut's non-modifier mask key");
        }
        // SAFETY: this guard uniquely owns the hook on its installing thread.
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
        }
    }
}

fn is_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: querying an OS virtual-key state does not borrow any resource.
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

fn mask_start_menu() -> bool {
    // A balanced unused key prevents Win release from opening Start after R
    // was consumed. This is the same 0xFF mask used by PowerToys Keyboard
    // Manager; no modifier is synthesized, released, or held on our behalf.
    let inputs = [mask_input(false), mask_input(true)];
    // SAFETY: INPUT's active union is keyboard for both fully initialized
    // records. Our tagged events bypass this hook before accessing state.
    let inserted = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if inserted == 1 {
        MASK_RELEASE_PENDING.set(true);
        let _ = release_pending_mask();
    }
    inserted == inputs.len() as u32
}

fn mask_input(release: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0xff),
                dwFlags: if release {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                dwExtraInfo: MASK_TAG,
                ..Default::default()
            },
        },
    }
}

fn release_pending_mask() -> bool {
    if MASK_RELEASE_PENDING.get() {
        // SAFETY: this releases only our own pending artificial key. Its tag
        // avoids recursive retries if SendInput immediately reenters the hook.
        if unsafe { SendInput(&[mask_input(true)], size_of::<INPUT>() as i32) } == 1 {
            MASK_RELEASE_PENDING.set(false);
        }
    }
    !MASK_RELEASE_PENDING.get()
}

fn record_win_trace(msg: u32, event: &KBDLLHOOKSTRUCT) {
    let vk = event.vkCode;
    let is_win = vk == u32::from(VK_LWIN.0) || vk == u32::from(VK_RWIN.0);
    let lw = is_down(VK_LWIN);
    let rw = is_down(VK_RWIN);
    let win_down = lw || rw;
    if is_win {
        LAST_WIN_TRACE_MS.set(Some(event.time));
    }
    let recent_win = LAST_WIN_TRACE_MS
        .get()
        .is_some_and(|t| event.time.wrapping_sub(t) <= 2_500);
    let is_arrow = vk == u32::from(VK_LEFT.0)
        || vk == u32::from(VK_RIGHT.0)
        || vk == u32::from(VK_UP.0)
        || vk == u32::from(VK_DOWN.0);
    let is_injected = (event.flags.0 & LLKHF_INJECTED.0) != 0;
    let is_mask = vk == 0xff;
    if !is_win && !((is_arrow || is_injected || is_mask) && (win_down || recent_win)) {
        return;
    }
    let mods = u8::from(lw)
        | (u8::from(rw) << 1)
        | (u8::from(is_down(VK_CONTROL)) << 2)
        | (u8::from(is_down(VK_MENU)) << 3)
        | (u8::from(is_down(VK_SHIFT)) << 4);
    // SAFETY: read-only foreground handle lookup inside low-level hook; no I/O or lock.
    let fg = unsafe { GetForegroundWindow() }.0 as isize;
    let trace = WinTrace {
        time: event.time,
        msg,
        vk,
        flags: event.flags.0,
        extra: event.dwExtraInfo,
        mods,
        fg,
    };
    WIN_TRACE.with(|cell| {
        if let Ok(mut queue) = cell.try_borrow_mut() {
            if queue.len() >= 64 {
                queue.pop_front();
            }
            queue.push_back(trace);
        }
    });
    if !TRACE_POSTED.replace(true) {
        let tid = THREAD_ID.get();
        if tid != 0 {
            // SAFETY: tid belongs to this hook's own message thread.
            let _ = unsafe { PostThreadMessageW(tid, FLUSH_TRACE, WPARAM(0), LPARAM(0)) };
        }
    }
}

fn flush_win_trace() {
    let batch: Vec<WinTrace> = WIN_TRACE.with(|cell| {
        cell.try_borrow_mut()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    });
    let self_pid = std::process::id();
    for entry in batch {
        let fg_hwnd = HWND(entry.fg as _);
        let mut class_buf = [0u16; 64];
        let mut fg_pid = 0u32;
        // SAFETY: read-only class name and process ID queries on the hook's message thread.
        let fg_class = if fg_hwnd.0.is_null() {
            "null".to_owned()
        } else {
            let len = unsafe {
                let _ = GetWindowThreadProcessId(fg_hwnd, Some(&mut fg_pid));
                GetClassNameW(fg_hwnd, &mut class_buf) as usize
            };
            if len > 0 {
                String::from_utf16_lossy(&class_buf[..len.min(class_buf.len())])
            } else {
                "unknown".to_owned()
            }
        };
        let msg_name = match entry.msg {
            WM_KEYDOWN => "kd",
            WM_KEYUP => "ku",
            WM_SYSKEYDOWN => "skd",
            WM_SYSKEYUP => "sku",
            _ => "?",
        };
        anyremote_debug_client::record_diagnostic(&format!(
            "win_hook t={} msg={} vk=0x{:02x} fl=0x{:02x} ex=0x{:x} m=lw{}rw{}c{}a{}s{} fg=0x{:x}({}:pid={}{})",
            entry.time,
            msg_name,
            entry.vk,
            entry.flags,
            entry.extra,
            (entry.mods & 1) != 0,
            (entry.mods & 2) != 0,
            (entry.mods & 4) != 0,
            (entry.mods & 8) != 0,
            (entry.mods & 16) != 0,
            entry.fg as usize,
            fg_class,
            fg_pid,
            if fg_pid == self_pid { ",self" } else { "" },
        ));
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, word: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0
        && matches!(
            word.0 as u32,
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
        )
    {
        // SAFETY: for a nonnegative WH_KEYBOARD_LL callback with a keyboard
        // message, Windows lends a valid KBDLLHOOKSTRUCT for this call.
        let event = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
        record_win_trace(word.0 as u32, event);
        if event.dwExtraInfo == MASK_TAG {
            // SAFETY: our balanced mask must reach the Shell unchanged.
            return unsafe { CallNextHookEx(None, code, word, data) };
        }
        let mask_released = release_pending_mask();
        if matches!(word.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN)
            && (event.vkCode == u32::from(VK_LEFT.0) || event.vkCode == u32::from(VK_RIGHT.0))
            && !is_down(VK_MENU)
            && !is_down(VK_SHIFT)
            && is_down(VK_CONTROL)
            && (is_down(VK_LWIN) || is_down(VK_RWIN))
        {
            let sides = [VK_LWIN, VK_RWIN, VK_LCONTROL, VK_RCONTROL].map(is_down);
            // SAFETY: reads the foreground root. This observation never
            // consumes or synthesizes any part of the native Shell chord.
            super::mapped_keys::observe_desktop_switch(
                unsafe { GetForegroundWindow() },
                event.time,
                sides,
            );
        }
        if event.vkCode == u32::from(VK_R.0) {
            let down = matches!(word.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            // Only R changes during this callback. Other keys' asynchronous
            // state is already current; do not query the current R transition.
            let plain_win = mask_released
                && (is_down(VK_LWIN) || is_down(VK_RWIN))
                && ![VK_CONTROL, VK_MENU, VK_SHIFT].into_iter().any(is_down);
            let mut state = KEY.get();
            let decision = state.handle(down, plain_win);
            KEY.set(state);
            match decision {
                Decision::Suppress => return LRESULT(1),
                Decision::Capture => {
                    // Never hold a TLS borrow across SendInput: Windows may
                    // reenter this hook for the two tagged mask events.
                    if mask_start_menu() {
                        return LRESULT(1);
                    }
                    // If injection is denied (e.g. an elevated foreground),
                    // leave native Win+R usable instead of swallowing input.
                    KEY.set(KeyState {
                        captured: false,
                        ..KEY.get()
                    });
                }
                Decision::Activate => {
                    // Switching foreground on R-down can make its paired UP
                    // invisible to this hook. The pair is now consumed and
                    // state is clear, even when Win was released before R.
                    if !POSTED.get() {
                        // SAFETY: the ID belongs to this hook's live message thread.
                        match unsafe {
                            PostThreadMessageW(THREAD_ID.get(), ACTIVATE, WPARAM(0), LPARAM(0))
                        } {
                            Ok(()) => POSTED.set(true),
                            Err(error) => diagnostic!("Cannot queue launcher shortcut: {error}"),
                        }
                    }
                    return LRESULT(1);
                }
                Decision::Pass => {}
            }
        }
    }
    // SAFETY: pass every unhandled event and negative code through unchanged.
    unsafe { CallNextHookEx(None, code, word, data) }
}

#[cfg(test)]
#[path = "launcher_hotkey_tests.rs"]
mod tests;
