//! Follow an observed movement while the original press remains owned by the
//! APP. A tab drag that subsequently creates another HWND keeps its real UP.
use super::*;
use anyremote_session::{RequestId, ServerEvent};
use std::collections::BTreeMap;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect, MonitorFromWindow};

pub(crate) struct SourceDrag {
    hit: RequestId,
    press: u64,
    pub epoch: u64,
    screen_down: [i32; 2],
    image_down: [i32; 2],
    attachment: u64,
    window: u64,
    layout: u64,
    source: [i32; 2],
    local: [i32; 2],
    last_local: [i32; 2],
    dpi: u32,
    crop: [u32; 2],
    surface: [u32; 2],
    confirmed: BTreeMap<u64, [i32; 2]>,
    motion: Motion,
}

#[derive(Default)]
struct Motion {
    inflight: Vec<RequestId>,
    pending: Option<[i32; 2]>,
    last: Option<[i32; 2]>,
}
impl Motion {
    fn next(&mut self, terminal: bool) -> Option<[i32; 2]> {
        if self.inflight.len() >= 4 && !terminal {
            return None;
        }
        let p = self.pending.take()?;
        if Some(p) == self.last {
            return None;
        }
        self.last = Some(p);
        Some(p)
    }
}
impl SourceDrag {
    pub fn queue(&mut self, point: [i32; 2]) {
        self.motion.pending = Some(point);
    }
    pub fn next(&mut self, terminal: bool) -> Option<(RequestId, [i32; 2])> {
        Some((self.hit, self.motion.next(terminal)?))
    }
    pub fn sent(&mut self, id: RequestId) {
        self.motion.inflight.push(id);
    }
    pub fn acknowledged(&mut self, event: &ServerEvent) -> Option<bool> {
        let ServerEvent::InputResult {
            attachment,
            request_id,
            outcome,
            ..
        } = event
        else {
            return None;
        };
        if *attachment != self.attachment {
            return None;
        }
        let index = self
            .motion
            .inflight
            .iter()
            .position(|id| id == request_id)?;
        self.motion.inflight.swap_remove(index);
        Some(matches!(outcome, anyremote_session::InputOutcome::Accepted))
    }
    pub fn original_point(
        &self,
        press: u64,
        screen: Option<[i32; 2]>,
    ) -> Option<(RequestId, [i32; 2])> {
        if press != self.press {
            return None;
        }
        let p = screen?;
        let axis = |i: usize| {
            let d = i64::from(p[i]) - i64::from(self.screen_down[i]);
            let offset = d
                .checked_mul(i64::from(self.crop[i]))?
                .checked_div(i64::from(self.surface[i]))?;
            i32::try_from(i64::from(self.image_down[i]).checked_add(offset)?).ok()
        };
        Some((self.hit, [axis(0)?, axis(1)?]))
    }
    pub fn observe(&mut self, event: &ServerEvent) {
        if let ServerEvent::Mapping {
            root_drag: Some(hit),
            attachment,
            mapping_id,
            mapping,
            ..
        } = event
            && *hit == self.hit
            && *attachment == self.attachment
            && let Some((id, geometry, surfaces)) = mapping.window()
            && id == self.window
            && geometry.layout_revision == self.layout
            && surfaces.len() == 1
            && surfaces[0].foreground
        {
            self.confirmed
                .insert(*mapping_id, [geometry.window[0], geometry.window[1]]);
            // A faster control stream must not retain an unbounded number of
            // mappings waiting for the first matching decoded frame.
            if self.confirmed.len() > 32 {
                self.confirmed.pop_first();
            }
        }
    }

    fn destination(&self, new: [i32; 2]) -> Option<[i32; 2]> {
        let axis = |i: usize| {
            let delta = i64::from(new[i]) - i64::from(self.source[i]);
            let scaled = delta
                .checked_mul(i64::from(self.surface[i]))?
                .checked_div(i64::from(self.crop[i]))?;
            i32::try_from(i64::from(self.local[i]).checked_add(scaled)?).ok()
        };
        Some([axis(0)?, axis(1)?])
    }
}

impl Viewer {
    fn live_drag_bounds(&self, press: u64) -> Option<(RECT, u32)> {
        let _scope = self.state.enter();
        let mut rect = RECT::default();
        // SAFETY: all queries run on the STA owning this top-level window and surface.
        unsafe {
            if current().left_press.get()?.0 != press
                || current().chorded_press.get()
                || GetCapture() != self.surface
                || GetFocus() != self.surface
                || GetForegroundWindow() != self.hwnd
                || GetAsyncKeyState(i32::from(VK_LBUTTON.0)) >= 0
                || IsZoomed(self.hwnd).as_bool()
                || IsIconic(self.hwnd).as_bool()
            {
                return None;
            }
            GetWindowRect(self.hwnd, &mut rect).ok()?;
            Some((rect, GetDpiForWindow(self.hwnd)))
        }
    }

    pub fn observe_drag(
        &self,
        hit: RequestId,
        press: u64,
        epoch: u64,
        image_down: [i32; 2],
        header: &VideoHeader,
    ) -> Option<SourceDrag> {
        let (window, geo, surfaces) = header.mapping.window()?;
        if surfaces.len() != 1 || !surfaces[0].foreground {
            return None;
        }
        let (r, dpi) = self.live_drag_bounds(press)?;
        let local = [r.left, r.top];
        let _scope = self.state.enter();
        let (_, screen_down) = current().left_press.get()?;
        Some(SourceDrag {
            hit,
            press,
            epoch,
            screen_down,
            image_down,
            attachment: header.attachment,
            window,
            layout: geo.layout_revision,
            source: [geo.window[0], geo.window[1]],
            local,
            last_local: local,
            dpi,
            crop: self.source_crop(header).size,
            surface: self.size().ok()?,
            confirmed: BTreeMap::new(),
            motion: Motion::default(),
        })
    }

    /// A missed or delayed frame can skip a translation. Every translation is
    /// anchored to the original two rectangles and cannot accumulate drift.
    pub fn follow_drag(&self, drag: &mut SourceDrag, header: &VideoHeader) -> bool {
        let Some((r, dpi)) = self.live_drag_bounds(drag.press) else {
            return false;
        };
        let Some((window, geo, surfaces)) = header.mapping.window() else {
            return false;
        };
        if header.attachment != drag.attachment
            || window != drag.window
            || surfaces.len() != 1
            || geo.layout_revision != drag.layout
            || dpi != drag.dpi
            || self.source_crop(header).size != drag.crop
            || self.size().ok() != Some(drag.surface)
            || [r.left, r.top] != drag.last_local
        {
            return false;
        }
        let found = drag.confirmed.remove(&header.mapping_id);
        drag.confirmed.retain(|k, _| *k > header.mapping_id);
        let Some(source) = found.filter(|s| *s == [geo.window[0], geo.window[1]]) else {
            return true;
        };
        let Some(to) = drag.destination(source) else {
            return false;
        };
        if to == drag.last_local {
            return true;
        }
        let Some(right) = to[0].checked_add(r.right.saturating_sub(r.left)) else {
            return false;
        };
        let Some(bottom) = to[1].checked_add(r.bottom.saturating_sub(r.top)) else {
            return false;
        };
        let bounds = RECT {
            left: to[0],
            top: to[1],
            right,
            bottom,
        };
        // SAFETY: restrict the update to this own already-active HWND and its current
        // monitor. This call changes only position, preserving focus, z-order and size.
        unsafe {
            if MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL)
                != MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONULL)
            {
                return false;
            }
            if SetWindowPos(
                self.hwnd,
                None,
                to[0],
                to[1],
                0,
                0,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
            )
            .is_err()
            {
                return false;
            }
        }
        drag.last_local = to;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_rate_motion_has_four_credits_and_one_immediate_final_position() {
        let mut state = Motion::default();
        for i in 1..=4 {
            state.pending = Some([i, 0]);
            assert_eq!(state.next(false), Some([i, 0]));
            state.inflight.push(RequestId::new(i as u64).unwrap());
        }
        for i in 5..4096 {
            state.pending = Some([i, 0]);
            assert!(state.next(false).is_none());
        }
        state.inflight.swap_remove(2);
        assert_eq!(state.next(false), Some([4095, 0]));
        state.inflight.push(RequestId::new(5).unwrap());
        state.pending = Some([4096, 0]);
        assert_eq!(state.next(true), Some([4096, 0]));
        state.pending = Some([4096, 0]);
        assert_eq!(state.next(true), None);
    }
    fn drag() -> SourceDrag {
        SourceDrag {
            hit: RequestId::new(2).unwrap(),
            press: 10,
            epoch: 4,
            screen_down: [-550, 72],
            image_down: [18, 24],
            attachment: 10,
            window: 20,
            layout: 1,
            source: [-100, 8],
            local: [30, 10],
            last_local: [30, 10],
            dpi: 144,
            crop: [200, 100],
            surface: [300, 150],
            confirmed: BTreeMap::new(),
            motion: Motion::default(),
        }
    }
    #[test]
    fn a_translated_window_cannot_double_the_distance_of_a_held_press() {
        let mut drag = drag();
        assert_eq!(drag.destination([-80, 28]), Some([60, 40]));
        drag.last_local = [60, 40];
        assert_eq!(drag.destination([-60, 48]), Some([90, 70]));
        assert_eq!(drag.destination([-100, 8]), Some([30, 10]));
        assert_eq!(
            drag.original_point(10, Some([-490, 132])),
            Some((drag.hit, [58, 64]))
        );
        assert!(drag.original_point(11, Some([-490, 132])).is_none());
    }
    #[test]
    fn movement_marks_are_bounded_and_cannot_cross_pressed_window_or_attachment() {
        let mut drag = drag();
        let mapped = crate::test_support::header(1, 1);
        let event = |id, attachment, hit| ServerEvent::Mapping {
            attachment,
            mapping_id: id,
            root_drag: hit,
            mapping: mapped.mapping.clone(),
            size: mapped.size,
        };
        drag.observe(&event(1, 99, Some(drag.hit)));
        drag.observe(&event(1, 10, RequestId::new(7)));
        assert!(drag.confirmed.is_empty());
        for i in 1..=65 {
            drag.observe(&event(i, 10, Some(drag.hit)));
        }
        assert_eq!(drag.confirmed.len(), 32);
        assert!(!drag.confirmed.contains_key(&33));
        assert_eq!(drag.confirmed.get(&65), Some(&[0, 0]));
    }
}
