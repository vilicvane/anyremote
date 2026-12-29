//! A process-scoped configurable global launcher shortcut hook (default `Win+R`).
//! Windows reserves Win chords for the Shell, so RegisterHotKey is not a reliable
//! replacement for Run or custom Win chords.
//!
//! Only trigger-key events belonging to the active shortcut are consumed. Modifier
//! events always pass through, including during shutdown, so this code never owns
//! a held modifier key. The hook runs on its own message thread and posts bounded
//! UI work.
use crate::settings::{
    MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN, ParsedShortcut, validate_shortcut_parts,
};
use std::{
    cell::Cell,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};
use tauri::{AppHandle, Emitter};
use windows::Win32::{
    Foundation::{HANDLE, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, GetCurrentThreadId, INFINITE, SetEvent},
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
            SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_LCONTROL,
            VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_R, VK_RCONTROL, VK_RIGHT, VK_RMENU,
            VK_RSHIFT, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetForegroundWindow, HHOOK, KBDLLHOOKSTRUCT, MSG,
            MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
            PostThreadMessageW, QS_ALLINPUT, SetWindowsHookExW, UnhookWindowsHookEx,
            WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

const ACTIVATE: u32 = WM_APP + 1;
const RECORDED: u32 = WM_APP + 2;
const RECORD_CANCELLED: u32 = WM_APP + 3;
const RECORD_CLEARED: u32 = WM_APP + 4;
const RECORD_INVALID: u32 = WM_APP + 5;

pub(super) const MASK_TAG: usize = 0x4152_5749;
pub(super) static INSTALLED: AtomicBool = AtomicBool::new(false);

static ACTIVE_CHORD: AtomicU32 = AtomicU32::new(
    ParsedShortcut {
        modifiers: MOD_WIN,
        vk: VK_R.0,
    }
    .pack(),
);
static CONFIG_GEN: AtomicU32 = AtomicU32::new(1);
static RECORDING: AtomicBool = AtomicBool::new(false);

pub(super) fn set_active_shortcut(shortcut: Option<ParsedShortcut>) {
    ACTIVE_CHORD.store(shortcut.map_or(0, ParsedShortcut::pack), Ordering::Release);
    CONFIG_GEN.fetch_add(1, Ordering::AcqRel);
}

pub(super) fn active_shortcut_label() -> Option<String> {
    ParsedShortcut::unpack(ACTIVE_CHORD.load(Ordering::Acquire)).and_then(ParsedShortcut::format)
}

pub(super) fn uses_plain_win_prefix() -> bool {
    INSTALLED.load(Ordering::Acquire)
        && ParsedShortcut::unpack(ACTIVE_CHORD.load(Ordering::Acquire))
            .is_some_and(|chord| chord.modifiers == MOD_WIN)
}

pub(super) fn set_recording(active: bool) {
    RECORDING.store(active, Ordering::Release);
    if !active {
        CONFIG_GEN.fetch_add(1, Ordering::AcqRel);
    }
}

thread_local! {
    static KEY: Cell<KeyState> = const { Cell::new(KeyState::new(false)) };
    static LAST_GEN: Cell<u32> = const { Cell::new(0) };
    static SWALLOW_RECORDED_VK: Cell<u16> = const { Cell::new(0) };
    static THREAD_ID: Cell<u32> = const { Cell::new(0) };
    static POSTED: Cell<bool> = const { Cell::new(false) };
    static MASK_RELEASE_PENDING: Cell<bool> = const { Cell::new(false) };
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

    fn handle(&mut self, down: bool, chord_matched: bool) -> Decision {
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
        self.captured = chord_matched;
        if chord_matched {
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
                        match message.message {
                            ACTIVATE => {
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
                            }
                            RECORDED => {
                                if let Some(formatted) =
                                    ParsedShortcut::unpack(message.wParam.0 as u32)
                                        .and_then(ParsedShortcut::format)
                                {
                                    let _ = app.emit("launcher-shortcut-recorded", formatted);
                                }
                            }
                            RECORD_CLEARED => {
                                let _ = app.emit("launcher-shortcut-recorded", "");
                            }
                            RECORD_CANCELLED => {
                                let _ = app.emit("launcher-shortcut-record-cancelled", ());
                            }
                            RECORD_INVALID => {
                                let mods = message.wParam.0 as u8;
                                let vk = message.lParam.0 as u16;
                                let reason = validate_shortcut_parts(mods, vk)
                                    .err()
                                    .unwrap_or_else(|| "Unsupported shortcut".into());
                                let _ = app.emit("launcher-shortcut-record-invalid", reason);
                            }
                            _ => {
                                // SAFETY: forward the initialized message as retrieved.
                                unsafe { DispatchMessageW(&message) };
                            }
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
            let initial_down = ParsedShortcut::unpack(ACTIVE_CHORD.load(Ordering::Acquire))
                .is_some_and(|chord| is_down(VIRTUAL_KEY(chord.vk)));
            KEY.set(KeyState::new(initial_down));
            LAST_GEN.set(CONFIG_GEN.load(Ordering::Acquire));
            let module = GetModuleHandleW(None).map_err(|error| error.to_string())?;
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(module.into()), 0)
                .map(Self)
                .map_err(|error| format!("无法启用全局快捷键：{error}"))
        }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        INSTALLED.store(false, Ordering::Release);
        RECORDING.store(false, Ordering::Release);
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

fn current_modifiers() -> u8 {
    let mut mods = 0u8;
    if is_down(VK_LWIN) || is_down(VK_RWIN) {
        mods |= MOD_WIN;
    }
    if is_down(VK_CONTROL) {
        mods |= MOD_CTRL;
    }
    if is_down(VK_MENU) {
        mods |= MOD_ALT;
    }
    if is_down(VK_SHIFT) {
        mods |= MOD_SHIFT;
    }
    mods
}

fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        VIRTUAL_KEY(vk as u16),
        VK_LWIN
            | VK_RWIN
            | VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
    )
}

fn mask_start_menu() -> bool {
    // A balanced unused key prevents Win release from opening Start (and Alt
    // release from focusing a menu bar) after the trigger key was consumed.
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
        if event.dwExtraInfo == MASK_TAG {
            // SAFETY: our balanced mask must reach the Shell unchanged.
            return unsafe { CallNextHookEx(None, code, word, data) };
        }
        let mask_released = release_pending_mask();
        let down = matches!(word.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);

        // Consume repeats and the matching key-up of a key just captured in recording mode.
        let swallow_vk = SWALLOW_RECORDED_VK.get();
        if swallow_vk != 0 {
            if event.vkCode == u32::from(swallow_vk) {
                if !down {
                    SWALLOW_RECORDED_VK.set(0);
                }
                return LRESULT(1);
            } else if down && !is_modifier_vk(event.vkCode) {
                SWALLOW_RECORDED_VK.set(0);
            }
        }

        if RECORDING.load(Ordering::Acquire) {
            if is_modifier_vk(event.vkCode) {
                // SAFETY: passes modifier keystrokes along the low-level keyboard hook chain.
                return unsafe { CallNextHookEx(None, code, word, data) };
            }
            if down {
                let mods = current_modifiers();
                let vk = event.vkCode as u16;
                if mods == 0 && event.vkCode == u32::from(VK_ESCAPE.0) {
                    RECORDING.store(false, Ordering::Release);
                    SWALLOW_RECORDED_VK.set(vk);
                    // SAFETY: THREAD_ID belongs to this hook's live message thread.
                    let _ = unsafe {
                        PostThreadMessageW(THREAD_ID.get(), RECORD_CANCELLED, WPARAM(0), LPARAM(0))
                    };
                    return LRESULT(1);
                }
                if mods == 0
                    && (event.vkCode == u32::from(VK_BACK.0)
                        || event.vkCode == u32::from(VK_DELETE.0))
                {
                    RECORDING.store(false, Ordering::Release);
                    SWALLOW_RECORDED_VK.set(vk);
                    // SAFETY: THREAD_ID belongs to this hook's live message thread.
                    let _ = unsafe {
                        PostThreadMessageW(THREAD_ID.get(), RECORD_CLEARED, WPARAM(0), LPARAM(0))
                    };
                    return LRESULT(1);
                }
                if mods & (MOD_WIN | MOD_ALT) != 0 {
                    let _ = mask_start_menu();
                }
                match validate_shortcut_parts(mods, vk) {
                    Ok(parsed) => {
                        RECORDING.store(false, Ordering::Release);
                        SWALLOW_RECORDED_VK.set(vk);
                        // SAFETY: THREAD_ID belongs to this hook's live message thread.
                        let _ = unsafe {
                            PostThreadMessageW(
                                THREAD_ID.get(),
                                RECORDED,
                                WPARAM(parsed.pack() as usize),
                                LPARAM(0),
                            )
                        };
                        return LRESULT(1);
                    }
                    Err(_) => {
                        SWALLOW_RECORDED_VK.set(vk);
                        // SAFETY: THREAD_ID belongs to this hook's live message thread.
                        let _ = unsafe {
                            PostThreadMessageW(
                                THREAD_ID.get(),
                                RECORD_INVALID,
                                WPARAM(mods as usize),
                                LPARAM(vk as isize),
                            )
                        };
                        return LRESULT(1);
                    }
                }
            }
            // SAFETY: passes non-down recording keystrokes along the hook chain.
            return unsafe { CallNextHookEx(None, code, word, data) };
        }

        if down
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

        let generation = CONFIG_GEN.load(Ordering::Acquire);
        if LAST_GEN.get() != generation {
            LAST_GEN.set(generation);
            let initial_down = ParsedShortcut::unpack(ACTIVE_CHORD.load(Ordering::Acquire))
                .is_some_and(|chord| is_down(VIRTUAL_KEY(chord.vk)));
            KEY.set(KeyState::new(initial_down));
        }

        if let Some(chord) = ParsedShortcut::unpack(ACTIVE_CHORD.load(Ordering::Acquire))
            && event.vkCode == u32::from(chord.vk)
        {
            let matched = mask_released && current_modifiers() == chord.modifiers;
            let mut state = KEY.get();
            let decision = state.handle(down, matched);
            KEY.set(state);
            match decision {
                Decision::Suppress => return LRESULT(1),
                Decision::Capture => {
                    // Never hold a TLS borrow across SendInput: Windows may
                    // reenter this hook for the two tagged mask events.
                    if chord.modifiers & (MOD_WIN | MOD_ALT) != 0 && !mask_start_menu() {
                        // If injection is denied (e.g. an elevated foreground),
                        // leave native chord usable instead of swallowing input.
                        KEY.set(KeyState {
                            captured: false,
                            ..KEY.get()
                        });
                        // SAFETY: passes uncaptured chord to the next hook in the chain.
                        return unsafe { CallNextHookEx(None, code, word, data) };
                    }
                    return LRESULT(1);
                }
                Decision::Activate => {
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
