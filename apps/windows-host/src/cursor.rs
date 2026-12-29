//! Event-driven remote cursor shape observation on the host's interactive desktop.
//!
//! Uses `SetWinEventHook(EVENT_OBJECT_NAMECHANGE)` filtered to `OBJID_CURSOR` so
//! cursor transitions wake the runtime's existing `MsgWaitForMultipleObjectsEx`
//! loop with zero polling timers, and compares against cached shared system
//! `IDC_*` handles before falling back to custom cursor plane extraction.
use anyremote_session::{CursorShape, StandardCursor};
use std::{
    cell::Cell,
    collections::HashSet,
    time::{Duration, Instant},
};

/// Bounded post-input settle probes after pointer injection.
/// Electron, Chromium, and WinUI 3 often apply `SetCursor()` asynchronously on
/// their next UI/compositor tick without emitting `EVENT_OBJECT_NAMECHANGE` for
/// `OBJID_CURSOR`. Two short one-shot checks (+16 ms, +48 ms) capture the
/// settled cursor shape even when the pointer stops over an unfocused window,
/// then return to zero-timer event-driven idle.
const SETTLE_DELAYS_MS: [u64; 2] = [16, 48];
use windows::{
    Win32::{
        Foundation::HWND,
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            WindowsAndMessaging::{
                CURSOR_SHOWING, CURSORINFO, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE,
                EVENT_OBJECT_SHOW, GetCursorInfo, HCURSOR, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS,
                IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_PERSON, IDC_PIN, IDC_SIZEALL,
                IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT,
                IMAGE_CURSOR, LR_SHARED, LoadImageW, OBJID_CURSOR, WINEVENT_OUTOFCONTEXT,
            },
        },
    },
    core::PCWSTR,
};

thread_local! {
    static CURSOR_DIRTY: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn cursor_win_event(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if id_object == OBJID_CURSOR.0 {
        CURSOR_DIRTY.set(true);
    }
}

struct CursorHook {
    name_change: HWINEVENTHOOK,
    visibility: HWINEVENTHOOK,
}

impl CursorHook {
    fn install() -> Option<Self> {
        CURSOR_DIRTY.set(true);
        // SAFETY: WINEVENT_OUTOFCONTEXT delivers callbacks on this runtime UI
        // thread while it pumps messages; Drop unhooks both before thread exit.
        let name_change = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_NAMECHANGE,
                EVENT_OBJECT_NAMECHANGE,
                None,
                Some(cursor_win_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if name_change.0.is_null() {
            return None;
        }
        // SAFETY: installs an out-of-context WinEvent hook for cursor show/hide on this thread; unhooked in Drop.
        let visibility = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_HIDE,
                None,
                Some(cursor_win_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        Some(Self {
            name_change,
            visibility,
        })
    }
}

impl Drop for CursorHook {
    fn drop(&mut self) {
        // SAFETY: unhooks handles created on this same runtime thread.
        unsafe {
            if !self.visibility.0.is_null() {
                let _ = UnhookWinEvent(self.visibility);
            }
            if !self.name_change.0.is_null() {
                let _ = UnhookWinEvent(self.name_change);
            }
        }
    }
}

const STANDARD_TABLE: [(PCWSTR, StandardCursor); 16] = [
    (IDC_ARROW, StandardCursor::Arrow),
    (IDC_IBEAM, StandardCursor::IBeam),
    (IDC_WAIT, StandardCursor::Wait),
    (IDC_CROSS, StandardCursor::Cross),
    (IDC_UPARROW, StandardCursor::UpArrow),
    (IDC_SIZENWSE, StandardCursor::SizeNwSe),
    (IDC_SIZENESW, StandardCursor::SizeNeSw),
    (IDC_SIZEWE, StandardCursor::SizeWe),
    (IDC_SIZENS, StandardCursor::SizeNs),
    (IDC_SIZEALL, StandardCursor::SizeAll),
    (IDC_NO, StandardCursor::No),
    (IDC_HAND, StandardCursor::Hand),
    (IDC_APPSTARTING, StandardCursor::AppStarting),
    (IDC_HELP, StandardCursor::Help),
    (IDC_PIN, StandardCursor::Pin),
    (IDC_PERSON, StandardCursor::Person),
];

pub(crate) struct Watcher {
    watchers: HashSet<u64>,
    hook: Option<CursorHook>,
    standard_handles: Vec<(usize, StandardCursor)>,
    last_key: Option<(bool, usize)>,
    last_shape: Option<CursorShape>,
    settle_base: Option<Instant>,
    settle_step: usize,
}

impl Default for Watcher {
    fn default() -> Self {
        let standard_handles = STANDARD_TABLE
            .into_iter()
            .filter_map(|(id, kind)| {
                // SAFETY: LR_SHARED returns a system-owned handle that must not be destroyed.
                let handle = unsafe { LoadImageW(None, id, IMAGE_CURSOR, 0, 0, LR_SHARED) }.ok()?;
                (!handle.0.is_null()).then_some((handle.0 as usize, kind))
            })
            .collect();
        Self {
            watchers: HashSet::new(),
            hook: None,
            standard_handles,
            last_key: None,
            last_shape: None,
            settle_base: None,
            settle_step: 0,
        }
    }
}

impl Watcher {
    pub fn set_watch(&mut self, connection: u64, enabled: bool) -> Option<CursorShape> {
        if enabled {
            self.watchers.insert(connection);
            if self.hook.is_none() {
                self.hook = CursorHook::install();
            }
            self.sample_now();
            self.last_shape.clone()
        } else {
            self.disconnect(connection);
            None
        }
    }

    pub fn disconnect(&mut self, connection: u64) {
        self.watchers.remove(&connection);
        if self.watchers.is_empty() {
            self.hook = None;
            self.last_key = None;
            self.last_shape = None;
            self.settle_base = None;
            self.settle_step = 0;
        }
    }

    pub fn mark_dirty(&mut self, now: Instant) {
        if !self.watchers.is_empty() {
            CURSOR_DIRTY.set(true);
            self.settle_base = Some(now);
            self.settle_step = 0;
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        if self.watchers.is_empty() {
            return None;
        }
        let base = self.settle_base?;
        let delay = *SETTLE_DELAYS_MS.get(self.settle_step)?;
        Some(base + Duration::from_millis(delay))
    }

    pub fn poll(&mut self, now: Instant) -> Option<(Vec<u64>, CursorShape)> {
        if self.watchers.is_empty() {
            return None;
        }
        let mut due = CURSOR_DIRTY.replace(false);
        while let Some(next) = self.deadline() {
            if now < next {
                break;
            }
            due = true;
            self.settle_step += 1;
            if self.settle_step >= SETTLE_DELAYS_MS.len() {
                self.settle_base = None;
            }
        }
        if !due || !self.sample_now() {
            return None;
        }
        let shape = self.last_shape.clone()?;
        Some((self.watchers.iter().copied().collect(), shape))
    }

    fn sample_now(&mut self) -> bool {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: GetCursorInfo reads the active desktop's current cursor metadata.
        if unsafe { GetCursorInfo(&mut info) }.is_err() {
            return false;
        }
        let showing = info.flags == CURSOR_SHOWING;
        let handle = if showing { info.hCursor.0 as usize } else { 0 };
        let key = (showing, handle);
        if self.last_key == Some(key) {
            return false;
        }
        let shape = if !showing || handle == 0 {
            CursorShape::Hidden
        } else if let Some((_, standard)) = self
            .standard_handles
            .iter()
            .find(|(cached, _)| *cached == handle)
        {
            CursorShape::Standard(*standard)
        } else {
            extract_custom_cursor(info.hCursor)
                .unwrap_or(CursorShape::Standard(StandardCursor::Arrow))
        };
        self.last_key = Some(key);
        self.last_shape = Some(shape);
        true
    }
}

fn extract_custom_cursor(handle: HCURSOR) -> Option<CursorShape> {
    let (meta, raw) = crate::window_icon::cursor_planes(handle).ok()?;
    let [w, h] = meta.size;
    if !(1..=64).contains(&w)
        || !(1..=64).contains(&h)
        || meta.hotspot[0] >= w
        || meta.hotspot[1] >= h
    {
        return None;
    }
    let color_len = if meta.color {
        (w as usize) * (h as usize) * 4
    } else {
        0
    };
    if raw.len() < color_len {
        return None;
    }
    let color = raw[..color_len].to_vec();
    let mask = raw[color_len..].to_vec();
    Some(CursorShape::Custom {
        size: meta.size,
        hotspot: meta.hotspot,
        masked: !mask.is_empty(),
        color,
        mask,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_cursor_table_loads_arrow_and_ibeam() {
        let watcher = Watcher::default();
        assert!(
            watcher
                .standard_handles
                .iter()
                .any(|(_, k)| *k == StandardCursor::Arrow)
        );
        assert!(
            watcher
                .standard_handles
                .iter()
                .any(|(_, k)| *k == StandardCursor::IBeam)
        );
        assert!(
            watcher
                .standard_handles
                .iter()
                .any(|(_, k)| *k == StandardCursor::Hand)
        );
    }

    #[test]
    fn settle_schedule_is_bounded_and_returns_to_idle() {
        let mut watcher = Watcher::default();
        watcher.watchers.insert(1);
        let t0 = Instant::now();
        watcher.mark_dirty(t0);
        assert_eq!(watcher.deadline(), Some(t0 + Duration::from_millis(16)));
        let _ = watcher.poll(t0);
        assert_eq!(watcher.deadline(), Some(t0 + Duration::from_millis(16)));
        let _ = watcher.poll(t0 + Duration::from_millis(16));
        assert_eq!(watcher.deadline(), Some(t0 + Duration::from_millis(48)));
        let _ = watcher.poll(t0 + Duration::from_millis(48));
        assert_eq!(watcher.deadline(), None);
    }
}
