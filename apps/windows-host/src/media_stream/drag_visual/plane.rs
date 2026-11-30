//! Sample only the native layer bound to this operation. The capture may cover
//! several monitors, with only a small rectangle of nontransparent pixels.
use super::{DragVisualSpec, Frame, worker::Signal};
use anyremote_session::drag_feedback::{Cursor, Header, Packet, Sprite};
use std::{
    cell::RefCell,
    sync::{Arc, Weak},
};
use windows::Win32::{
    Foundation::HWND,
    System::{
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        SystemInformation::GetTickCount64,
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};

thread_local! { static WAKE:RefCell<Weak<Signal>>=const {RefCell::new(Weak::new())}; }
pub(super) struct CursorEvents(Vec<HWINEVENTHOOK>);
impl CursorEvents {
    pub fn new(signal: Arc<Signal>) -> Self {
        WAKE.with_borrow_mut(|s| *s = Arc::downgrade(&signal));
        let mut hooks = Vec::new();
        for event in [
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_NAMECHANGE,
        ] {
            // SAFETY: delivery occurs on this private message thread; callback only signals.
            let hook = unsafe {
                SetWinEventHook(
                    event,
                    event,
                    None,
                    Some(changed),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if !hook.0.is_null() {
                hooks.push(hook);
            }
        }
        Self(hooks)
    }
}
unsafe extern "system" fn changed(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if object == OBJID_CURSOR.0 {
        WAKE.with_borrow(|s| {
            if let Some(s) = s.upgrade() {
                s.notify()
            }
        });
    }
}
impl Drop for CursorEvents {
    fn drop(&mut self) {
        for h in self.0.drain(..) {
            // SAFETY: this thread registered the hook.
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
        WAKE.with_borrow_mut(|s| *s = Weak::new());
    }
}

// Capture timestamps are QPC-relative. A newer MOVE may already have advanced
// GetCursorInfo when the compositor delivers the corresponding older picture.
fn pointer_at(c: &CURSORINFO, captured: i64) -> [i32; 2] {
    let now = [c.ptScreenPos.x, c.ptScreenPos.y];
    let mut qpc = 0;
    let mut hz = 0;
    // SAFETY: all these queries use local output storage. Mouse history uses
    // the low signed 16 bits of each physical display coordinate.
    unsafe {
        if QueryPerformanceCounter(&mut qpc).is_err()
            || QueryPerformanceFrequency(&mut hz).is_err()
            || hz <= 0
        {
            return now;
        }
        let age = (i128::from(qpc) * 10_000_000 / i128::from(hz) - i128::from(captured)) / 10_000;
        if !(0..=1000).contains(&age) {
            return now;
        }
        let cutoff = (GetTickCount64() as u32).wrapping_sub(age as u32);
        let last = MOUSEMOVEPOINT {
            x: now[0] & 0xffff,
            y: now[1] & 0xffff,
            ..Default::default()
        };
        let mut history = [MOUSEMOVEPOINT::default(); 64];
        let n = GetMouseMovePointsEx(
            size_of::<MOUSEMOVEPOINT>() as u32,
            &last,
            &mut history,
            GMMP_USE_DISPLAY_POINTS,
        );
        if n > 0
            && let Some(p) = history[..n as usize]
                .iter()
                .find(|p| cutoff.wrapping_sub(p.time) as i32 >= 0)
        {
            return [i32::from(p.x as i16), i32::from(p.y as i16)];
        }
    }
    now
}

fn trim(size: [u32; 2], pixels: &[u8]) -> Option<([u32; 2], [u32; 2], Vec<u8>)> {
    let [w, h] = size.map(|n| n as usize);
    if w == 0 || h == 0 || pixels.len() != w.checked_mul(h)?.checked_mul(4)? {
        return None;
    }
    let mut lo = [w, h];
    let mut hi = [0, 0];
    for (y, line) in pixels.chunks_exact(w * 4).enumerate() {
        let row = line.as_chunks::<4>().0;
        if let Some(x) = row.iter().position(|p| p[3] != 0) {
            lo = [lo[0].min(x), lo[1].min(y)];
            hi = [hi[0].max(row.iter().rposition(|p| p[3] != 0)? + 1), y + 1];
        }
    }
    if hi[1] == 0 {
        return Some(([0, 0], [0, 0], Vec::new()));
    }
    let [width, height] = [hi[0] - lo[0], hi[1] - lo[1]];
    if width * height > 4 * 1024 * 1024 {
        return None;
    }
    let mut out = Vec::with_capacity(width * height * 4);
    for row in pixels.chunks_exact(w * 4).skip(lo[1]).take(height) {
        out.extend_from_slice(&row[4 * lo[0]..4 * hi[0]])
    }
    Some((lo.map(|v| v as u32), [width as u32, height as u32], out))
}

#[derive(Default)]
pub(super) struct Sampler {
    sprite: Sprite,
    pixels: Vec<u8>,
    cursor: Option<(Cursor, Vec<u8>)>,
    handle: Option<usize>,
    sequence: u64,
}

impl Sampler {
    pub fn sample(&mut self, spec: DragVisualSpec, frame: Option<&Frame>) -> Option<Packet> {
        let attachment = spec.detached?;
        let rect = spec.bounds()?;
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: GetCursorInfo returns a borrowed cursor and physical hotspot in this PMv2 thread.
        unsafe {
            GetCursorInfo(&mut info).ok()?;
        }
        let mut changed = false;
        if let Some(f) = frame.filter(|f| super::matches_extent(rect, f.size())) {
            let point = pointer_at(&info, f.timestamp_100ns());
            let (lo, size, pixels) = trim(f.size(), &f.read_bgra().ok()?)?;
            let sprite = Sprite {
                size,
                offset: if size == [0, 0] {
                    [0, 0]
                } else {
                    [
                        rect.left.checked_add(lo[0] as i32)?.checked_sub(point[0])?,
                        rect.top.checked_add(lo[1] as i32)?.checked_sub(point[1])?,
                    ]
                },
            };
            changed = self.sprite.size != sprite.size || self.pixels != pixels;
            self.sprite = sprite;
            self.pixels = pixels;
        }
        let handle = if info.flags == CURSOR_SHOWING {
            info.hCursor.0 as usize
        } else {
            0
        };
        if self.handle != Some(handle) {
            self.cursor = if handle != 0 {
                Some(crate::window_icon::cursor_planes(info.hCursor).ok()?)
            } else {
                None
            };
            self.handle = Some(handle);
            changed = true;
        }
        if !changed || spec.bounds() != Some(rect) {
            return None;
        }
        let mut raw = self.pixels.clone();
        if let Some((_, bytes)) = &self.cursor {
            raw.extend_from_slice(bytes);
        }
        self.sequence = self.sequence.checked_add(1)?;
        Packet::pack(
            Header {
                attachment,
                press: spec.press,
                sequence: self.sequence,
                sprite: self.sprite,
                cursor: self.cursor.as_ref().map(|c| c.0),
            },
            &raw,
        )
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::trim;

    #[test]
    fn trim_only_the_native_planes_empty_margins() {
        let mut plane = vec![0; 7 * 3 * 4];
        plane[4 * 9..4 * 10].copy_from_slice(&[10, 21, 32, 40]);
        plane[4 * 18..4 * 19].copy_from_slice(&[2, 3, 5, 8]);
        let (origin, size, bytes) = trim([7, 3], &plane).unwrap();
        assert_eq!((origin, size), ([2, 1], [3, 2]));
        assert_eq!(&bytes[..4], &[10, 21, 32, 40]);
        assert_eq!(&bytes[20..], &[2, 3, 5, 8]);
        assert_eq!(trim([3, 1], &[0; 12]).unwrap().1, [0, 0]);
    }
}
