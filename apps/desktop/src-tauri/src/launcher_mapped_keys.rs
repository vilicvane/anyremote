//! Keep the launcher's Win+R, including its Win prefix, on the client. Ordinary
//! chords are delivered to the video surface as soon as their other key or
//! mouse button identifies them. Every HWND on this thread shares one focus.
use std::cell::Cell;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

const SUBCLASS: usize = 0x4157;
thread_local! {
    static KEYS: Cell<(HWND, Prefix)> = Cell::new((HWND::default(), Prefix::default()));
}

#[derive(Clone, Copy)]
struct Message(u32, WPARAM, LPARAM);

#[derive(Clone, Copy)]
struct Held {
    first: Message,
    repeat: Option<Message>,
    repeats: u64,
}

impl Held {
    fn key(self) -> usize {
        self.first.1.0
    }

    fn replay(self, hwnd: HWND) {
        let Message(message, key, flags) = self.first;
        // SAFETY: only called inside the video surface's subclass, with the
        // original message kind, key and lParam from this same focused HWND.
        unsafe { DefSubclassProc(hwnd, message, key, flags) };
        if let Some(Message(message, key, flags)) = self.repeat {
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
    held: [Option<Held>; 2],
    consumed: u8,
    delivered: u8,
}

fn win_bit(key: usize) -> u8 {
    if key == usize::from(VK_LWIN.0) {
        1
    } else if key == usize::from(VK_RWIN.0) {
        2
    } else {
        0
    }
}

impl Prefix {
    fn cancel(&mut self) {
        for held in std::mem::take(&mut self.held).into_iter().flatten() {
            self.consumed |= win_bit(held.key());
        }
    }

    fn defer(&mut self, message: Message) {
        let bit = win_bit(message.1.0);
        if self.consumed & bit != 0 {
            return;
        }
        if let Some(key) = self
            .held
            .iter_mut()
            .flatten()
            .find(|k| k.key() == message.1.0)
        {
            key.repeat = Some(message);
            key.repeats = key.repeats.saturating_add(u64::from(message.2.0 as u16));
        } else if let Some(slot) = self.held.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(Held {
                first: message,
                repeat: None,
                repeats: 0,
            });
        }
    }

    fn flush(&mut self) -> [Option<Held>; 2] {
        let pending = std::mem::take(&mut self.held);
        for held in pending.iter().flatten() {
            self.delivered |= win_bit(held.key());
        }
        pending
    }
}

pub(super) fn install(root: HWND) -> windows::core::Result<()> {
    // SAFETY: Presenting runs on the owning GUI thread. Each mapped root has
    // one video child.
    let surface = unsafe { GetWindow(root, GW_CHILD) }?;
    // SAFETY: the same thread owns the video child. Rebinding the same
    // subclass ID is idempotent and carries no borrowed callback data.
    unsafe { SetWindowSubclass(surface, Some(surface_proc), SUBCLASS, 0) }.ok()
}

unsafe extern "system" fn surface_proc(
    hwnd: HWND,
    msg: u32,
    key: WPARAM,
    flags: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let (owner, mut prefix) = KEYS.get();
    if matches!(msg, WM_KILLFOCUS | WM_NCDESTROY) {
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
            let bit = win_bit(key.0);
            // SAFETY: this is the extra info of the current input message.
            let mask = key_event
                && key.0 == 0xff
                && unsafe { GetMessageExtraInfo() }.0 as usize == super::hotkey::MASK_TAG;
            if mask {
                prefix.cancel();
            } else if down
                && bit != 0
                && prefix.delivered & bit == 0
                && super::hotkey::INSTALLED.load(std::sync::atomic::Ordering::Acquire)
                && ![VK_CONTROL, VK_MENU, VK_SHIFT].into_iter().any(|modifier| {
                    // SAFETY: GetKeyState observes modifiers at message time.
                    unsafe { GetKeyState(i32::from(modifier.0)) < 0 }
                })
            {
                prefix.defer(Message(msg, key, flags));
            } else if key_event && bit != 0 && prefix.consumed & bit != 0 {
                prefix.consumed &= !bit;
            } else {
                let pending = prefix.flush();
                if key_event && !down {
                    prefix.delivered &= !bit;
                } else if down {
                    prefix.delivered |= bit;
                }
                KEYS.set((hwnd, prefix));
                for held in pending.into_iter().flatten() {
                    held.replay(hwnd);
                }
                // SAFETY: continue the original input after any saved modifier.
                return unsafe { DefSubclassProc(hwnd, msg, key, flags) };
            }
            KEYS.set((hwnd, prefix));
            return LRESULT(0);
        }
    }
    // SAFETY: pass all unrelated window messages to the existing receiver.
    unsafe { DefSubclassProc(hwnd, msg, key, flags) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(key: usize, flags: isize) -> Message {
        Message(WM_KEYDOWN, WPARAM(key), LPARAM(flags))
    }

    #[test]
    fn tagged_mask_cancels_only_unsent_sides_and_their_repeats() {
        let mut prefix = Prefix::default();
        prefix.defer(win(0x5c, 0x15c0001));
        prefix.flush();
        prefix.defer(win(0x5b, 0x15b0001));
        prefix.defer(win(0x5b, 0x415b0002));
        prefix.cancel();
        prefix.defer(win(0x5b, 0x415b0001));
        assert!(prefix.flush().into_iter().all(|key| key.is_none()));
        assert_eq!(prefix.consumed, 1);
        assert_eq!(prefix.delivered, 2);
    }

    #[test]
    fn ordinary_input_flushes_original_sides_in_order_with_repeat_flags() {
        let mut prefix = Prefix::default();
        prefix.defer(win(0x5c, 0x15c0001));
        prefix.defer(win(0x5b, 0x15b0001));
        prefix.defer(win(0x5b, 0x415b0002));
        prefix.defer(win(0x5b, 0x415b0003));
        let [right, left] = prefix.flush().map(Option::unwrap);
        assert_eq!((right.key(), right.first.2.0), (0x5c, 0x15c0001));
        assert_eq!((left.key(), left.first.2.0), (0x5b, 0x15b0001));
        assert_eq!(left.repeat.unwrap().2.0, 0x415b0003);
        assert_eq!(left.repeats, 5);
        assert_eq!(prefix.delivered, 3);
        assert_eq!(prefix.consumed, 0);
    }
}
