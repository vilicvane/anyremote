//! Keep launcher and desktop-switch shortcuts local. Forward a deferred prefix
//! to the video surface as soon as an ordinary key or mouse action identifies it.
use std::{cell::Cell, sync::atomic::Ordering};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            ActivateKeyboardLayout, GetKeyState, HKL, KLF_SETFORPROCESS, VK_CANCEL, VK_CONTROL,
            VK_HOME, VK_LWIN, VK_MENU, VK_PAUSE, VK_RWIN, VK_SHIFT,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

pub(super) const WM_APP_CYCLE_LOCAL_IME: u32 = WM_APP + 0x49;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesktopEscapeAction {
    RevealBarOrLauncher,
    ExitDesktop,
}

fn match_desktop_escape_key(
    vk: usize,
    desktop: bool,
    ctrl: bool,
    alt: bool,
    win: bool,
    shift: bool,
) -> Option<DesktopEscapeAction> {
    if !desktop || !ctrl || !alt || win || shift {
        return None;
    }
    if vk == usize::from(VK_HOME.0) {
        Some(DesktopEscapeAction::RevealBarOrLauncher)
    } else if vk == usize::from(VK_PAUSE.0) || vk == usize::from(VK_CANCEL.0) {
        Some(DesktopEscapeAction::ExitDesktop)
    } else {
        None
    }
}

#[path = "launcher_desktop_switch.rs"]
mod desktop_switch;
pub(super) fn observe_desktop_switch(root: HWND, time: u32, sides: [bool; 4]) {
    desktop_switch::observe(root, time, sides);
}
pub(super) fn active_desktop_surface(foreground: HWND) -> Option<HWND> {
    desktop_switch::active_desktop_surface(foreground)
}

const SUBCLASS: usize = 0x4157;
thread_local! {
    static KEYS: Cell<(HWND, Prefix)> = Cell::new((HWND::default(), Prefix::default()));
}

#[derive(Clone, Copy)]
struct Message(u32, WPARAM, LPARAM, u32);

#[derive(Clone, Copy)]
struct Held {
    first: Message,
    repeat: Option<Message>,
    repeats: u64,
}

impl Held {
    fn replay(self, hwnd: HWND) {
        let Message(message, key, flags, _) = self.first;
        // SAFETY: only called inside the video surface's subclass, with the
        // original message kind, key and lParam from this same focused HWND.
        unsafe { DefSubclassProc(hwnd, message, key, flags) };
        if let Some(Message(message, key, flags, _)) = self.repeat {
            let mut remaining = self.repeats;
            while remaining > 0 {
                let n = remaining.min(u64::from(u16::MAX));
                let flags = LPARAM((flags.0 & !0xffff) | n as isize);
                // SAFETY: same native repeat flags and bounded Win32 repeat count.
                unsafe { DefSubclassProc(hwnd, message, key, flags) };
                remaining -= n;
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Prefix {
    held: [Option<Held>; 4],
    consumed: u8,
    delivered: u8,
    reserved: u8,
    arrows: u8,
}

impl Message {
    fn modifier(self) -> u8 {
        match self.1.0 {
            0x5b => 1,
            0x5c => 2, // VK_LWIN, VK_RWIN
            0xa2 => 4,
            0xa3 => 8, // VK_LCONTROL, VK_RCONTROL
            0x11 if self.2.0 & (1 << 24) != 0 => 8,
            0x11 => 4, // WM_KEY* normally supplies generic VK_CONTROL
            _ => 0,
        }
    }

    fn arrow(self) -> u8 {
        match self.1.0 {
            0x25 => 1,
            0x27 => 2,
            _ => 0,
        }
    }
}

impl Prefix {
    fn cancel_launcher_prefix(&mut self) {
        for slot in &mut self.held {
            if let Some(held) = *slot
                && held.first.modifier() & 3 != 0
            {
                self.consumed |= held.first.modifier();
                self.reserved &= !held.first.modifier();
                *slot = None;
            }
        }
    }

    fn defer(&mut self, message: Message) {
        let bit = message.modifier();
        if self.consumed & bit != 0 {
            return;
        }
        if let Some(key) = self
            .held
            .iter_mut()
            .flatten()
            .find(|k| k.first.modifier() == bit)
        {
            key.repeat = Some(message);
            key.repeats = key.repeats.saturating_add(u64::from(message.2.0 as u16));
        } else {
            // A local chord can release an earlier side while keeping a later
            // one. Compact before appending to retain physical DOWN order.
            let mut present = self.held.into_iter().flatten();
            self.held = std::array::from_fn(|_| present.next());
            if let Some(slot) = self.held.iter_mut().find(|slot| slot.is_none()) {
                *slot = Some(Held {
                    first: message,
                    repeat: None,
                    repeats: 0,
                });
            }
        }
    }

    fn flush(&mut self, keep: u8) -> [Option<Held>; 4] {
        let mut pending = [None; 4];
        for (out, slot) in pending.iter_mut().zip(&mut self.held) {
            if let Some(held) = *slot
                && held.first.modifier() & keep == 0
            {
                self.delivered |= held.first.modifier();
                self.reserved &= !held.first.modifier();
                *out = slot.take();
            }
        }
        pending
    }

    fn reserve(&mut self, mut claimed: impl FnMut(u8, u32) -> bool) {
        for held in self.held.iter().flatten() {
            let bit = held.first.modifier();
            if claimed(bit, held.first.3) {
                self.reserved |= bit;
            }
        }
    }

    // None suppresses this window message only. Physical events always remain
    // available to Explorer, which may take both arrow events for itself.
    fn route(
        &mut self,
        input: Message,
        mode: KeyMode,
        now: Modifiers,
        mask: bool,
        claimed: impl FnMut(u8, u32) -> bool,
    ) -> Option<[Option<Held>; 4]> {
        let down = matches!(input.0, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(input.0, WM_KEYUP | WM_SYSKEYUP);
        let bit = if up || down {
            input.modifier() & if mode.desktop { 15 } else { 3 }
        } else {
            0
        };
        let arrow = if mode.desktop && (up || down) {
            input.arrow()
        } else {
            0
        };
        let repeat = input.2.0 & (1 << 30) != 0;
        if mask {
            self.cancel_launcher_prefix();
            return None;
        }
        if self.consumed & bit != 0 {
            if up {
                self.consumed &= !bit;
            }
            return None;
        }
        let pending = self
            .held
            .iter()
            .flatten()
            .fold(0, |m, k| m | k.first.modifier());
        if mode.desktop && (up || down) {
            if arrow != 0 && down && now.win && now.control && !now.alt_shift {
                self.reserve(|_, _| true);
                return None;
            }
            if arrow != 0 && (up || repeat) && self.arrows & arrow == 0 {
                return None;
            }
            if bit != 0 && (up || repeat) && (pending | self.delivered) & bit == 0 {
                return None; // A different focus owned the original DOWN.
            }
            if up && bit != 0 {
                if !mode.hook && pending & 3 != 0 && pending & 12 != 0 {
                    // Shell may consume the arrow even if hook startup failed.
                    self.reserve(|_, _| true);
                } else {
                    self.reserve(claimed);
                }
                if self.reserved & bit != 0 {
                    let slot = self
                        .held
                        .iter_mut()
                        .find(|h| h.is_some_and(|k| k.first.modifier() == bit));
                    if let Some(slot) = slot {
                        *slot = None;
                    }
                    self.reserved &= !bit;
                    return None;
                }
            }
        }
        if down
            && bit != 0
            && self.delivered & bit == 0
            && !now.alt_shift
            && (mode.desktop || mode.hook && !now.control)
        {
            self.defer(input);
            return None;
        }
        // A modifier release does not turn the unused remainder of a local
        // chord into a remote modifier tap. A subsequent real command can use it.
        let saved = self.flush(if up && bit != 0 { self.reserved } else { 0 });
        if down {
            self.delivered |= bit;
            self.arrows |= arrow;
        }
        if up {
            self.delivered &= !bit;
            self.arrows &= !arrow;
        }
        Some(saved)
    }
}

#[derive(Clone, Copy)]
struct KeyMode {
    desktop: bool,
    hook: bool,
}

#[derive(Clone, Copy, Default)]
struct Modifiers {
    win: bool,
    control: bool,
    alt_shift: bool,
}

pub(super) fn install(root: HWND, desktop: bool) -> windows::core::Result<()> {
    // SAFETY: Presenting runs on the owning GUI thread. Each mapped root has
    // one video child.
    let surface = unsafe { GetWindow(root, GW_CHILD) }?;
    // SAFETY: the same thread owns the video child. Rebinding the same
    // subclass ID is idempotent and carries no borrowed callback data.
    unsafe { SetWindowSubclass(surface, Some(surface_proc), SUBCLASS, usize::from(desktop)) }
        .ok()?;
    if desktop_switch::bind(root, surface, desktop) && KEYS.get().0 == surface {
        KEYS.set((HWND::default(), Prefix::default()));
    }
    Ok(())
}

unsafe extern "system" fn surface_proc(
    hwnd: HWND,
    msg: u32,
    key: WPARAM,
    flags: LPARAM,
    id: usize,
    desktop: usize,
) -> LRESULT {
    let (owner, mut prefix) = KEYS.get();
    if msg == WM_APP_CYCLE_LOCAL_IME {
        // HKL_NEXT = 1, HKL_PREV = 0: cycle local IME / keyboard layout on the
        // viewer thread without losing foreground focus or tearing down sync.
        let target = HKL(if key.0 != 0 { 0usize } else { 1usize } as *mut _);
        // SAFETY: ActivateKeyboardLayout cycles installed layouts for this GUI thread.
        let _ = unsafe { ActivateKeyboardLayout(target, KLF_SETFORPROCESS) };
        return LRESULT(0);
    }
    if matches!(msg, WM_KILLFOCUS | WM_NCDESTROY) {
        if desktop != 0 {
            desktop_switch::reset(hwnd, msg == WM_NCDESTROY);
        }
        if hwnd == owner {
            KEYS.set((HWND::default(), Prefix::default()));
        }
        if msg == WM_NCDESTROY {
            // SAFETY: this callback owns this window's subclass entry.
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(surface_proc), id) };
        }
    } else {
        let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        let key_event = down || matches!(msg, WM_KEYUP | WM_SYSKEYUP);
        let button = matches!(
            msg,
            WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_MBUTTONDOWN
                | WM_MBUTTONUP
                | WM_XBUTTONDOWN
                | WM_XBUTTONUP
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
        );
        if key_event || button {
            if owner != hwnd {
                prefix = Prefix::default();
            }
            // SAFETY: this is the extra info of the current input message.
            let mask = key_event
                && key.0 == 0xff
                && unsafe { GetMessageExtraInfo() }.0 as usize == super::hotkey::MASK_TAG;
            let mode = KeyMode {
                desktop: desktop != 0,
                hook: super::hotkey::uses_plain_win_prefix(),
            };
            // SAFETY: GetKeyState and GetMessageTime refer to the current GUI message.
            let (now, time, alt_down, shift_down) = unsafe {
                let held = |vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| {
                    GetKeyState(i32::from(vk.0)) < 0
                };
                let alt_down = held(VK_MENU);
                let shift_down = held(VK_SHIFT);
                (
                    Modifiers {
                        win: held(VK_LWIN) || held(VK_RWIN),
                        control: held(VK_CONTROL),
                        alt_shift: alt_down || shift_down,
                    },
                    GetMessageTime() as u32,
                    alt_down,
                    shift_down,
                )
            };
            if key_event
                && let Some(action) = match_desktop_escape_key(
                    key.0,
                    mode.desktop,
                    now.control,
                    alt_down,
                    now.win,
                    shift_down,
                )
            {
                let repeat = flags.0 & (1 << 30) != 0;
                if down
                    && !repeat
                    // SAFETY: retrieves the owning root desktop viewer HWND on this GUI thread.
                    && let Ok(root) = unsafe { GetParent(hwnd) }
                {
                    match action {
                        DesktopEscapeAction::RevealBarOrLauncher => {
                            crate::desktop_bar::reveal_or_open_launcher(root);
                        }
                        DesktopEscapeAction::ExitDesktop => {
                            crate::desktop_bar::exit_desktop(root);
                        }
                    }
                }
                return LRESULT(0);
            }
            if mode.desktop && super::hotkey::INSTALLED.load(Ordering::Acquire) {
                // Full Desktop mode shortcuts (Alt+Tab, Win, Win+R/D/E/Tab,
                // Win+Space local IME cycle, and Win+Ctrl+Left/Right virtual
                // desktop switch) are routed deterministically in WH_KEYBOARD_LL.
                // Forward all surface key messages directly without deferring
                // Ctrl/Win or dropping modifier key-ups across focus returns.
                // SAFETY: passes the unmodified keyboard/mouse message to the surface.
                return unsafe { DefSubclassProc(hwnd, msg, key, flags) };
            }
            let routed = prefix.route(
                Message(msg, key, flags, time),
                mode,
                now,
                mask,
                |bit, from| desktop_switch::claimed(hwnd, bit, from, time),
            );
            KEYS.set((hwnd, prefix));
            if let Some(pending) = routed {
                for held in pending.into_iter().flatten() {
                    held.replay(hwnd);
                }
                // SAFETY: continue the original input after any saved modifier.
                return unsafe { DefSubclassProc(hwnd, msg, key, flags) };
            }
            return LRESULT(0);
        }
    }
    // SAFETY: pass all unrelated window messages to the existing receiver.
    unsafe { DefSubclassProc(hwnd, msg, key, flags) }
}

#[cfg(test)]
#[path = "launcher_mapped_key_tests.rs"]
mod tests;
