//! Follow only the source geometry published for the initiating client-area press.
use super::*;
use crate::gesture::{Gesture, Motion};
#[cfg(test)]
use anyremote_session::PointerGestureSample;
use anyremote_session::{Geometry, MappedPointerPoint, RequestId, ServerEvent, media::ViewMapping};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Gdi::{
    HMONITOR, MONITOR_DEFAULTTONULL, MonitorFromRect, MonitorFromWindow,
};

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Move,
    Resize,
}

struct Mark {
    change: Change,
    geometry: Geometry,
    size: [u32; 2],
}

fn root(mapping: &ViewMapping, window: u64) -> Option<&Geometry> {
    let (_, _, surfaces) = mapping.window()?;
    if !surfaces
        .iter()
        .any(|s| s.window_id == window && s.foreground)
    {
        return None;
    }
    presented_root(mapping, window)
}

fn presented_root(mapping: &ViewMapping, window: u64) -> Option<&Geometry> {
    let (id, geometry, surfaces) = mapping.window()?;
    let mut matches = surfaces
        .iter()
        .filter(|surface| surface.window_id == window);
    let surface = matches.next()?;
    (id == window && matches.next().is_none() && surface.enabled && surface.geometry == *geometry)
        .then_some(geometry)
}

fn size(bounds: [i32; 4]) -> Option<[i32; 2]> {
    let w = bounds[2].checked_sub(bounds[0])?;
    let h = bounds[3].checked_sub(bounds[1])?;
    (w > 0 && h > 0).then_some([w, h])
}

fn edges(g: &Geometry) -> [i64; 4] {
    std::array::from_fn(|i| i64::from(g.client[i]) - i64::from(g.window[i]))
}

pub(crate) struct SourceDrag {
    gesture: Gesture,
    header: VideoHeader,
    attachment: u64,
    window: u64,
    last_landing_attachment: Option<u64>,
    source: Geometry,
    local: [i32; 4],
    last_local: [i32; 4],
    monitor: HMONITOR,
    dpi: u32,

    confirmed: BTreeMap<u64, Mark>,
    applied: u64,
    position_revision: u64,
    translation: Option<Geometry>,
    remote_restore: Option<Geometry>,
    system_move_size: bool,
    was_maximized: bool,
    unmaximized_remote: bool,
    awaiting_foreground: bool,
    caption_offered: bool,
    // The input lease remains on the source until physical UP. Only the
    // local top-level window's position follows the native screen samples.
    local_caption: bool,
    follow: bool,
    release_deadline: Option<Instant>,
}
impl SourceDrag {
    pub fn awaits_foreground_frame(&mut self, header: &VideoHeader, foreground: bool) -> bool {
        if !self.awaiting_foreground || self.attachment != header.attachment {
            return false;
        }
        if foreground && root(&header.mapping, self.window).is_some() {
            self.awaiting_foreground = false;
            return false;
        }
        // Repainting can produce several mappings of the same background
        // geometry before both the source directory and video report focus.
        presented_root(&header.mapping, self.window) == Some(&self.source)
    }

    pub fn awaiting_caption_projection(&self) -> bool {
        self.caption_offered && !self.local_caption && self.release_deadline.is_none()
    }

    pub fn has_pending_remote_restore(&self) -> bool {
        self.remote_restore.is_some()
            && self.was_maximized
            && !self.local_caption
            && self.release_deadline.is_none()
    }
    pub fn reobserve(&self, viewer: &Viewer, request: u64, frame: &VideoHeader) -> Option<Self> {
        let next = viewer.observe_drag(
            RequestId::new(request)?,
            self.gesture.contact(),
            self.gesture.epoch(),
            self.gesture.origin(),
            frame,
        )?;
        (self.monitor == next.monitor && self.dpi == next.dpi).then_some(next)
    }

    pub fn feedback_origin(&self) -> crate::drag::PressOrigin {
        self.gesture.origin()
    }

    pub fn contact(&self) -> u64 {
        self.gesture.contact()
    }

    pub fn epoch(&self) -> u64 {
        self.gesture.epoch()
    }

    pub fn set_epoch(&mut self, epoch: u64) {
        self.gesture.set_epoch(epoch);
    }

    pub fn hit(&self) -> Option<RequestId> {
        self.gesture.hit()
    }

    pub fn down(&self) -> Option<RequestId> {
        self.gesture.down()
    }

    pub fn button(&self) -> anyremote_input::Button {
        self.gesture.button()
    }

    pub fn header(&self) -> &VideoHeader {
        &self.header
    }

    pub fn refresh_header(&mut self, header: &VideoHeader) {
        if header.attachment == self.attachment {
            self.header = header.clone();
        }
    }

    pub fn last_landing_attachment(&self) -> Option<u64> {
        self.last_landing_attachment
    }

    pub fn source_point(&self) -> MappedPointerPoint {
        self.gesture.source()
    }

    pub fn point_at(&self, screen: [i32; 2]) -> Option<[i32; 2]> {
        self.gesture.origin().point(screen)
    }

    pub fn binding(&self) -> Option<crate::gesture::Binding> {
        self.gesture.binding()
    }

    pub fn preserves_drag_modifiers(&self) -> bool {
        self.gesture.preserves_drag_modifiers()
    }

    pub fn origin_released(&self) -> bool {
        self.gesture.origin_released()
    }

    pub fn mark_origin_released(&mut self) {
        self.gesture.mark_origin_released();
    }

    pub fn follows_source(&self) -> bool {
        self.follow
    }

    pub fn stop_following(&mut self) {
        self.follow = false;
    }

    pub fn mapped_motion(
        &mut self,
        contact: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
    ) -> Option<Motion> {
        self.gesture.mapped_motion(contact, screen, over)
    }

    pub fn mapped_release_displacement(
        &self,
        contact: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
    ) -> Option<Motion> {
        self.gesture
            .mapped_release_displacement(contact, screen, over)
    }

    #[cfg(test)]
    pub fn bind_landing(&mut self, down: RequestId, members: Vec<u64>) {
        let gesture = &mut self.gesture;
        assert!(gesture.promote(
            down,
            gesture.supports_ordered_release(),
            gesture.presented_landings(),
            members,
            gesture.preserves_drag_modifiers(),
        ));
    }

    pub fn promote(
        &mut self,
        down: RequestId,
        supports_ordered_release: bool,
        presented_landings: bool,
        members: Vec<u64>,
        preserves_drag_modifiers: bool,
    ) -> bool {
        self.gesture.promote(
            down,
            supports_ordered_release,
            presented_landings,
            members,
            preserves_drag_modifiers,
        )
    }

    pub fn promote_mapped(&mut self, down: RequestId) -> bool {
        self.gesture.promote_mapped(down)
    }

    #[cfg(test)]
    pub fn landing(&self, over: Option<MappedPointerPoint>) -> Option<PointerGestureSample> {
        self.gesture.landing(over)
    }

    pub fn move_at(
        &mut self,
        press: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
    ) -> bool {
        if let Some(target) = over.filter(|p| p.attachment != self.attachment) {
            self.last_landing_attachment = Some(target.attachment);
        }
        self.gesture
            .root_motion(press, screen, over, self.release_deadline.is_none())
    }
    pub fn next(&mut self, terminal: bool) -> Option<(RequestId, Motion)> {
        if self.release_deadline.is_some() {
            return None;
        }
        self.gesture.next_root(terminal)
    }

    /// Submit the final position from the physical UP, including when Windows
    /// didn't dispatch a separate MOVE there. The legacy edge is only for
    /// routes whose button command still addresses the source image.
    pub fn finish_motion(
        &mut self,
        press: u64,
        screen: [i32; 2],
        over: Option<MappedPointerPoint>,
        legacy_point: [i32; 2],
    ) -> Option<[i32; 2]> {
        if let Some(target) = over.filter(|p| p.attachment != self.attachment) {
            self.last_landing_attachment = Some(target.attachment);
        }
        self.gesture.finish_root(
            press,
            screen,
            over,
            legacy_point,
            !self.moving_window() && !self.projects_caption(),
        )
    }
    pub fn sent(&mut self, id: RequestId) {
        self.gesture.sent(id);
    }
    #[cfg(test)]
    pub fn release_dependencies(&mut self) -> Vec<RequestId> {
        self.gesture.release_dependencies()
    }
    pub fn acknowledged(&mut self, event: &ServerEvent) -> Option<bool> {
        self.gesture.acknowledged(event)
    }
    #[cfg(test)]
    pub fn original_point(
        &self,
        press: u64,
        screen: Option<[i32; 2]>,
    ) -> Option<(RequestId, [i32; 2])> {
        if press != self.gesture.contact()
            || self.release_deadline.is_some()
            || self.gesture.released()
        {
            return None;
        }
        Some((self.gesture.hit()?, self.gesture.origin().point(screen?)?))
    }

    /// A source move or resize measured while held can arrive after button-up.
    /// Keep matching control marks and presented frames without sending input.
    pub fn release(&mut self, press: u64, now: Instant) -> bool {
        if self.local_caption
            || self.gesture.contact() != press
            || self.release_deadline.is_some()
            || (!self.gesture.moved() && !self.system_move_size)
            || !self.gesture.release(press)
        {
            return false;
        }
        self.release_deadline = Some(now + Duration::from_secs(2));
        true
    }

    pub fn release_deadline(&self) -> Option<Instant> {
        self.release_deadline
    }

    pub fn release_order(
        &mut self,
        up: crate::input_state::Pointer,
        over: Option<MappedPointerPoint>,
        frame: &VideoHeader,
    ) -> crate::gesture::Release {
        self.gesture.release_order(up, over, frame)
    }

    /// Only a source-confirmed system move/size loop takes the press away from
    /// client-area editing. Geometry may continue to arrive after physical UP.
    pub fn moving_window(&self) -> bool {
        self.system_move_size && self.release_deadline.is_none()
    }

    pub fn projects_caption(&self) -> bool {
        self.local_caption
    }

    pub fn was_maximized(&self) -> bool {
        self.was_maximized
    }

    /// Returns true only for a live, press-bound caption placement offer.
    pub fn observe(&mut self, event: &ServerEvent) -> bool {
        if let ServerEvent::WindowChanged {
            window,
            root_translation: Some(tag),
        } = event
        {
            let g = &window.geometry;
            let same_window = Some(tag.press) == self.gesture.hit()
                && tag.attachment == self.attachment
                && window.window_id == self.window
                && window.foreground
                && window.enabled
                && window.visible
                && !window.minimized;
            if same_window
                && self.was_maximized
                && window.mode == Some(anyremote_session::WindowMode::Normal)
                && !self.local_caption
                && self.release_deadline.is_none()
            {
                self.system_move_size = true;
                if tag.caption_drag {
                    self.caption_offered = true;
                    return true;
                }
                self.remote_restore = Some(g.clone());
                return false;
            }
            if same_window
                && size(g.window).is_some()
                && g.position_revision >= self.position_revision
                && g.position_revision > self.source.position_revision
                && self
                    .translation
                    .as_ref()
                    .is_none_or(|last| last.position_revision <= g.position_revision)
            {
                self.system_move_size = true;
                self.caption_offered |= tag.caption_drag;
                if g.position_revision > self.position_revision && !self.local_caption {
                    self.translation = Some(g.clone());
                }
                return tag.caption_drag && !self.local_caption && self.release_deadline.is_none();
            }
            return false;
        }
        let ServerEvent::Mapping {
            root_drag,
            root_resize,
            attachment,
            mapping_id,
            mapping,
            size: image_size,
        } = event
        else {
            return false;
        };
        if *attachment != self.attachment || *mapping_id <= self.applied {
            return false;
        }
        let Some(geometry) = root(mapping, self.window) else {
            return false;
        };
        let change = match (root_drag, root_resize) {
            (Some(id), None)
                if Some(*id) == self.gesture.hit()
                    && size(geometry.window).is_some()
                    && ((geometry.layout_revision == self.source.layout_revision
                        && size(geometry.window) == size(self.source.window))
                        || geometry.position_revision > self.source.position_revision) =>
            {
                Change::Move
            }
            (None, Some(id))
                if Some(*id) == self.gesture.hit() && edges(geometry) == edges(&self.source) =>
            {
                Change::Resize
            }
            _ => return false,
        };
        self.system_move_size = true;
        self.confirmed.insert(
            *mapping_id,
            Mark {
                change,
                geometry: geometry.clone(),
                size: *image_size,
            },
        );
        if self.confirmed.len() > 32 {
            self.confirmed.pop_first();
        }
        false
    }

    fn translation_destination(&self, new: [i32; 4]) -> Option<[i32; 4]> {
        size(new)?;
        let origin = self.gesture.origin();
        let shift = |axis: usize| {
            let delta = i64::from(new[axis]) - i64::from(self.source.window[axis]);
            delta
                .checked_mul(i64::from(origin.extent[axis]))?
                .checked_div(i64::from(origin.pixels[axis]))
        };
        let dx = shift(0)?;
        let dy = shift(1)?;
        let bounds = [
            i32::try_from(i64::from(self.local[0]).checked_add(dx)?).ok()?,
            i32::try_from(i64::from(self.local[1]).checked_add(dy)?).ok()?,
            i32::try_from(i64::from(self.local[2]).checked_add(dx)?).ok()?,
            i32::try_from(i64::from(self.local[3]).checked_add(dy)?).ok()?,
        ];
        size(bounds)?;
        Some(bounds)
    }

    fn destination(&self, new: [i32; 4]) -> Option<[i32; 4]> {
        size(new)?;
        let origin = self.gesture.origin();
        let edge = |i: usize| {
            let axis = i % 2;
            let delta = i64::from(new[i]) - i64::from(self.source.window[i]);
            let scaled = delta
                .checked_mul(i64::from(origin.extent[axis]))?
                .checked_div(i64::from(origin.pixels[axis]))?;
            i32::try_from(i64::from(self.local[i]).checked_add(scaled)?).ok()
        };
        let bounds = [edge(0)?, edge(1)?, edge(2)?, edge(3)?];
        size(bounds)?;
        Some(bounds)
    }
}

enum Follow {
    Wait,
    Apply([i32; 4]),
    End,
}

impl SourceDrag {
    fn frame(&mut self, header: &VideoHeader) -> Follow {
        if header.attachment != self.attachment {
            return Follow::End;
        }
        if self.unmaximized_remote {
            if let Some(g) = self.translation.take()
                && size(g.window).is_some()
                && g.position_revision > self.position_revision
            {
                self.position_revision = g.position_revision;
                return self
                    .translation_destination(g.window)
                    .map_or(Follow::End, Follow::Apply);
            }
            return Follow::Wait;
        }
        let Some(geometry) = root(&header.mapping, self.window) else {
            return Follow::End;
        };
        if let Some(g) = self.translation.take()
            && g.position_revision > self.position_revision
            && g.position_revision >= geometry.position_revision
        {
            self.position_revision = g.position_revision;
            return self
                .translation_destination(g.window)
                .map_or(Follow::End, Follow::Apply);
        }
        // A pure translation does not change a single pixel in this surface's
        // coordinate system. The Host has already measured its position. A
        // static app may never paint another frame for this move.
        if let Some((&id, mark)) = self.confirmed.last_key_value()
            && id > self.applied.max(header.mapping_id)
            && mark.change == Change::Move
            && mark.geometry.position_revision >= self.position_revision
        {
            let to = mark.geometry.window;
            self.position_revision = mark.geometry.position_revision;
            self.applied = id;
            self.confirmed.clear();
            return self
                .translation_destination(to)
                .map_or(Follow::End, Follow::Apply);
        }
        if header.mapping_id <= self.applied {
            return Follow::Wait;
        }
        self.confirmed.retain(|id, _| *id >= header.mapping_id);
        let Some(mark) = self.confirmed.remove(&header.mapping_id) else {
            // The matching control event may still be in flight. Neither its
            // absence nor a change in the image dimensions authorizes a write.
            return Follow::Wait;
        };
        if mark.geometry != *geometry
            || mark.size != header.size
            || (mark.change == Change::Resize && edges(geometry) != edges(&self.source))
        {
            return Follow::End;
        }
        self.applied = header.mapping_id;
        if mark.change == Change::Move && mark.geometry.position_revision < self.position_revision {
            return Follow::Wait;
        }
        self.position_revision = self.position_revision.max(mark.geometry.position_revision);
        let next = if mark.change == Change::Move {
            self.translation_destination(geometry.window)
        } else {
            self.destination(geometry.window)
        };
        next.map_or(Follow::End, Follow::Apply)
    }
}

/// Scale the in-window grip when crossing DPI boundaries. Positions elsewhere
/// on the Windows virtual screen, including negative coordinates, stay physical.
fn caption_position(
    rect: [i32; 4],
    down: [i32; 2],
    original_dpi: u32,
    screen: [i32; 2],
    dpi: u32,
) -> Option<[i32; 2]> {
    if dpi == 0 || original_dpi == 0 {
        return None;
    }
    let axis = |i: usize| {
        let grip = i64::from(down[i]) - i64::from(rect[i]);
        let offset = grip.checked_mul(i64::from(dpi))? / i64::from(original_dpi);
        i32::try_from(i64::from(screen[i]).checked_sub(offset)?).ok()
    };
    Some([axis(0)?, axis(1)?])
}

fn outer(hwnd: HWND) -> Option<[i32; 4]> {
    let mut rect = RECT::default();
    // SAFETY: caller supplies the viewer's own top-level window.
    unsafe { GetWindowRect(hwnd, &mut rect).ok()? };
    Some([rect.left, rect.top, rect.right, rect.bottom])
}

fn display(hwnd: HWND) -> (HMONITOR, u32) {
    // SAFETY: caller supplies the viewer's live top-level window on its own STA.
    unsafe {
        (
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL),
            GetDpiForWindow(hwnd),
        )
    }
}

#[derive(PartialEq, Eq, Debug)]
enum NativePress {
    Held,
    AwaitingButtonUp,
    Released,
    Lost,
}

impl NativePress {
    fn classify(
        down: bool,
        pressed: Option<u64>,
        press: u64,
        capture: HWND,
        surface: HWND,
    ) -> Self {
        if pressed == Some(press) && capture == surface {
            if down {
                Self::Held
            } else {
                Self::AwaitingButtonUp
            }
        } else if !down && pressed.is_none() && capture.0.is_null() {
            Self::Released
        } else {
            Self::Lost
        }
    }
}

/// Returns true when a translating remote window should hand off to local
/// `WM_NCLBUTTONDOWN(HTCAPTION)` so OS Snap / Snap Layouts / top-edge maximize /
/// FancyZones can take over even when a same-thread sibling window exists.
fn at_snap_edge(
    bounds: RECT,
    point: [i32; 2],
    shift_down: bool,
    other_viewer_at_top: bool,
) -> bool {
    if shift_down {
        return true;
    }
    let [x, y] = point;
    let at_left_or_right = x <= bounds.left + 12 || x >= bounds.right - 13;
    let at_top = y <= bounds.top + 8 && !other_viewer_at_top;
    at_left_or_right || at_top
}

impl Viewer {
    /// When a remote window stays in remote `SourceMove` (for example, because
    /// another top-level window exists on the same remote UI thread), hand off
    /// to local `WM_NCLBUTTONDOWN(HTCAPTION)` once the user drags into a
    /// client monitor snap edge or holds `Shift` for zone snapping.
    pub fn should_handoff_snap_edge(&self, drag: &SourceDrag) -> bool {
        if !drag.moving_window()
            || drag.projects_caption()
            || drag.was_maximized()
            || !self.handles_hit(anyremote_session::WindowHit::Caption)
        {
            return false;
        }
        let mut cursor = POINT::default();
        // SAFETY: read-only cursor, monitor, and modifier state queries on the viewer STA.
        unsafe {
            if GetCursorPos(&mut cursor).is_err() {
                return false;
            }
            let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONULL);
            let Ok(info) = monitor_details(monitor) else {
                return false;
            };
            let shift_down = GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0;
            // Skip `self.hwnd` and any passthrough drag surfaces so dragging a
            // detached tab window up to a maximized sibling's top tab bar or
            // left edge sees the sibling viewer underneath instead of triggering
            // a local OS snap handoff that cancels the remote tab merge.
            let underneath =
                super::pointer::resolve_hit_excluding(cursor, WindowFromPoint(cursor), self.hwnd);
            let root = if underneath.0.is_null() {
                HWND::default()
            } else {
                GetAncestor(underneath, GA_ROOT)
            };
            let over_other_viewer =
                !root.0.is_null() && root != self.hwnd && state::registered(root).is_some();
            if over_other_viewer && !shift_down {
                return false;
            }
            at_snap_edge(
                info.rcMonitor,
                [cursor.x, cursor.y],
                shift_down,
                over_other_viewer && cursor.y <= info.rcMonitor.top + 8,
            )
        }
    }

    /// Capture the intent at the physical UP; the caller waits for the source
    /// to release its native move loop before changing the viewer's show state.
    pub fn caption_snap_monitor(&self, point: [i32; 2]) -> Option<HMONITOR> {
        let [x, y] = point;
        let mut arranging = windows::core::BOOL::default();
        // SAFETY: read-only queries in this viewer's physical screen space.
        let monitor = unsafe {
            SystemParametersInfoW(
                SPI_GETWINARRANGING,
                0,
                Some((&raw mut arranging).cast()),
                Default::default(),
            )
            .ok()?;
            MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL)
        };
        let bounds = monitor_details(monitor).ok()?.rcMonitor;
        (arranging.as_bool()
            && self
                .state
                .frame
                .get()
                .unwrap_or(frame::STANDARD)
                .can_maximize
            && at_top_edge(bounds, point))
        .then_some(monitor)
    }

    pub fn place_caption_snap(&self, press: u64, monitor: HMONITOR) -> bool {
        if self.native_press(press) != NativePress::Released {
            return false;
        }
        let _scope = self.state.enter();
        if display(self.hwnd).0 != monitor {
            // The grip can cross a monitor boundary while most of the window
            // remains on the old display. User32 maximizes on the HWND's monitor.
            let Ok(info) = monitor_details(monitor) else {
                return false;
            };
            let Some([w, h]) = outer(self.hwnd).and_then(size) else {
                return false;
            };
            let area = info.rcWork;
            let w = w.min(area.right - area.left);
            let h = h.min(area.bottom - area.top);
            let previous = self.state.exact_video_resize.replace(true);
            // SAFETY: move only the released viewer into the chosen monitor's work area.
            let placed = unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    area.left,
                    area.top,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
            };
            self.state.exact_video_resize.set(previous);
            if placed.is_err() || display(self.hwnd).0 != monitor {
                return false;
            }
        }
        true
    }

    pub fn finish_caption_snap(&self, press: u64, monitor: HMONITOR) {
        if self.native_press(press) != NativePress::Released || display(self.hwnd).0 != monitor {
            return;
        }
        let _scope = self.state.enter();
        // SAFETY: a confirmed local caption drag on this mapped HWND just
        // ended. WM_SIZE takes the same mode-sync path as the maximize button.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
        }
    }

    /// Hands off a remote-confirmed top-level titlebar drag (`GUI_INMOVESIZE` on
    /// the remote root, including drag-to-restore from a maximized window) to
    /// Windows' native `WM_NCLBUTTONDOWN(HTCAPTION)` move loop on the local
    /// viewer HWND, emitting `EVENT_SYSTEM_MOVESIZESTART` so native OS snap
    /// layouts and window managers work identically across all frame types.
    pub fn handoff_caption_move(&self, drag: &mut SourceDrag, header: &VideoHeader) -> bool {
        if drag.was_maximized {
            return self.handoff_maximized_caption_move(drag, header);
        }
        if self.native_caption_press(drag.contact()) != NativePress::Held
            || header.attachment != drag.attachment
            || root(&header.mapping, drag.window).is_none()
            || !self
                .state
                .mapped_view
                .get()
                .is_some_and(|v| v.attachment == drag.attachment)
            || outer(self.hwnd) != Some(drag.last_local)
            || !self.handles_hit(anyremote_session::WindowHit::Caption)
        {
            return false;
        }
        let mut cursor = POINT::default();
        // SAFETY: cursor is writable and this thread uses physical coordinates.
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            return false;
        }
        // Apply the small pre-handoff displacement once so the grab anchor stays
        // glued to the live pointer when native WM_NCLBUTTONDOWN takes over.
        if !self.place_caption(drag, [cursor.x, cursor.y]) {
            return false;
        }
        self.frame_gesture(
            drag.contact(),
            drag.attachment,
            anyremote_session::WindowHit::Caption,
            Instant::now() + Duration::from_millis(250),
        )
        .is_ok()
    }

    fn handoff_maximized_caption_move(&self, drag: &mut SourceDrag, header: &VideoHeader) -> bool {
        if self.native_press_for(drag.contact(), true, true) != NativePress::Held
            || header.attachment != drag.attachment
            || !self
                .state
                .mapped_view
                .get()
                .is_some_and(|v| v.attachment == drag.attachment)
            || !self.handles_hit(anyremote_session::WindowHit::Caption)
        {
            return false;
        }
        // SAFETY: queries and placement belong to this GUI thread's live HWND.
        unsafe {
            if !IsZoomed(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() {
                return false;
            }
            let mut cursor = POINT::default();
            if GetCursorPos(&mut cursor).is_err() {
                return false;
            }
            let Ok(work) = work_area(self.hwnd) else {
                return false;
            };
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(self.hwnd, &mut placement).is_err() {
                return false;
            }
            let normal = placement.rcNormalPosition;
            let restored_w = (normal.right - normal.left).max(160);
            let restored_h = (normal.bottom - normal.top).max(120);
            let origin = drag.gesture.origin().screen;
            let max_w = (work.right - work.left).max(1);
            let ratio = (f64::from(origin[0] - work.left) / f64::from(max_w)).clamp(0.0, 1.0);
            let x = cursor.x - (f64::from(restored_w) * ratio).round() as i32;
            let grab_y = (origin[1] - work.top).clamp(8, (restored_h / 4).max(32));
            let y = cursor.y - grab_y;

            let previous = self.state.exact_video_resize.replace(true);
            self.show_without_mode_intent(SW_SHOWNORMAL);
            let moved = SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                restored_w,
                restored_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            self.state.exact_video_resize.set(previous);
            if moved.is_err() || IsZoomed(self.hwnd).as_bool() {
                return false;
            }
            if let Some(mut view) = self.state.mapped_view.get() {
                view.last_viewport = None;
                self.state.mapped_view.set(Some(view));
            }
            if GetCapture() != self.surface {
                SetCapture(self.surface);
            }
        }
        self.frame_gesture(
            drag.contact(),
            drag.attachment,
            anyremote_session::WindowHit::Caption,
            Instant::now() + Duration::from_millis(250),
        )
        .is_ok()
    }

    /// Restores a maximized local viewer HWND in lockstep with a remote
    /// non-caption `SourceMove` (for example, dragging a maximized single-tab
    /// browser window by its tab), keeping `SetCapture(self.surface)` and the
    /// remote left-button drag active without triggering `WM_CANCELMODE`.
    pub fn apply_remote_source_restore(
        &self,
        drag: &mut SourceDrag,
        header: &VideoHeader,
        workspace_displays: bool,
        workspace_origin: [i32; 2],
    ) -> bool {
        let _scope = self.state.enter();
        let Some(restored) = drag.remote_restore.take() else {
            return false;
        };
        if self.native_press_for(drag.contact(), true, true) != NativePress::Held
            || header.attachment != drag.attachment
            || !self
                .state
                .mapped_view
                .get()
                .is_some_and(|v| v.attachment == drag.attachment)
        {
            return false;
        }
        let Some([src_w, src_h]) = size(restored.window) else {
            return false;
        };
        // SAFETY: queries and placement belong to this GUI thread's live HWND.
        let actual = unsafe {
            if !IsZoomed(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() {
                return false;
            }
            let previous = self.state.exact_video_resize.replace(true);
            self.show_without_mode_intent(SW_SHOWNORMAL);
            let dpi = GetDpiForWindow(self.hwnd).max(1);
            let bounds = if workspace_displays {
                let mut frame = RECT::default();
                if frame::outer_rect(self.hwnd, &mut frame, dpi).is_ok() {
                    let client_w = (restored.client[2] - restored.client[0]).max(160);
                    let client_h = (restored.client[3] - restored.client[1]).max(120);
                    Some((
                        restored.client[0]
                            .saturating_sub(workspace_origin[0])
                            .saturating_add(frame.left),
                        restored.client[1]
                            .saturating_sub(workspace_origin[1])
                            .saturating_add(frame.top),
                        client_w.saturating_add(frame.right - frame.left),
                        client_h.saturating_add(frame.bottom - frame.top),
                    ))
                } else {
                    None
                }
            } else if let (Ok(cursor), Ok(work)) = (
                {
                    let mut pt = POINT::default();
                    GetCursorPos(&mut pt).map(|()| pt)
                },
                work_area(self.hwnd),
            ) {
                let origin = drag.gesture.origin();
                let w = ((i64::from(src_w) * i64::from(origin.extent[0]))
                    / i64::from(origin.pixels[0].max(1)))
                .clamp(160, i64::from(work.right - work.left).max(160))
                    as i32;
                let h = ((i64::from(src_h) * i64::from(origin.extent[1]))
                    / i64::from(origin.pixels[1].max(1)))
                .clamp(120, i64::from(work.bottom - work.top).max(120))
                    as i32;
                let max_w = (work.right - work.left).max(1);
                let ratio =
                    (f64::from(origin.screen[0] - work.left) / f64::from(max_w)).clamp(0.0, 1.0);
                let x = cursor.x - (f64::from(w) * ratio).round() as i32;
                let grab_y = (origin.screen[1] - work.top).clamp(8, (h / 4).max(32));
                let y = cursor.y - grab_y;
                Some((x, y, w, h))
            } else {
                None
            };
            let moved = bounds.map(|(x, y, w, h)| {
                SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)
            });
            self.state.exact_video_resize.set(previous);
            if !matches!(moved, Some(Ok(()))) || IsZoomed(self.hwnd).as_bool() {
                return false;
            }
            if let Some(mut view) = self.state.mapped_view.get() {
                view.last_viewport = None;
                self.state.mapped_view.set(Some(view));
            }
            if GetCapture() != self.surface {
                SetCapture(self.surface);
            }
            let Some(actual) = outer(self.hwnd) else {
                return false;
            };
            actual
        };
        let (monitor, dpi) = display(self.hwnd);
        drag.was_maximized = false;
        drag.unmaximized_remote = true;
        drag.source = restored;
        drag.local = actual;
        drag.last_local = actual;
        drag.monitor = monitor;
        drag.dpi = dpi;
        drag.position_revision = drag.source.position_revision;
        drag.confirmed.clear();
        true
    }

    pub fn begin_caption_projection(&self, drag: &mut SourceDrag, header: &VideoHeader) {
        if self.native_press(drag.contact()) != NativePress::Held
            || header.attachment != drag.attachment
            || root(&header.mapping, drag.window).is_none()
            || !self
                .state
                .mapped_view
                .get()
                .is_some_and(|v| v.attachment == drag.attachment)
            || outer(self.hwnd) != Some(drag.last_local)
        {
            return;
        }
        // Catch up to the physical grip once. Subsequent positions use the
        // original WM_MOUSEMOVE samples, independently of the input channel.
        let mut cursor = POINT::default();
        // SAFETY: cursor is writable and this thread uses physical coordinates.
        if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
            drag.local_caption = self.place_caption(drag, [cursor.x, cursor.y]);
        }
    }

    pub fn project_caption_sample(
        &self,
        drag: &mut SourceDrag,
        sample: SurfacePoint,
        up: bool,
    ) -> bool {
        if !drag.local_caption {
            return true;
        }
        if sample.press != drag.contact() || self.newer_surface_press(drag.contact()) {
            return false;
        }
        match self.native_press(drag.contact()) {
            NativePress::Held if !up => (),
            NativePress::Released if up => (),
            // User32 can drain physical UP before the actor reads the preceding MOVE.
            NativePress::AwaitingButtonUp | NativePress::Released if !up => return true,
            _ => return false,
        }
        sample.screen.is_some_and(|p| self.place_caption(drag, p))
    }

    fn place_caption(&self, drag: &mut SourceDrag, screen: [i32; 2]) -> bool {
        if outer(self.hwnd) != Some(drag.last_local) {
            return false;
        }
        // SAFETY: only the viewer's own PMv2 window is measured and moved.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let Some([x, y]) = caption_position(
            drag.local,
            drag.gesture.origin().screen,
            drag.dpi,
            screen,
            dpi,
        ) else {
            return false;
        };
        if drag.last_local[..2] == [x, y] {
            return true;
        }
        let previous = self.state.exact_video_resize.replace(true);
        // SAFETY: preserve this viewer's z-order, activation and client extent.
        let result = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
            )
        };
        self.state.exact_video_resize.set(previous);
        if result.is_err() {
            return false;
        }
        let Some(actual) = outer(self.hwnd) else {
            return false;
        };
        drag.last_local = actual;
        true
    }

    pub fn finish_caption_projection(&self) {
        let _scope = self.state.enter();
        viewport_changed(self.hwnd);
    }

    fn newer_surface_press(&self, previous: u64) -> bool {
        // WndProc can have dispatched the next physical click before the
        // preceding network UP settles. Both observations concern this one
        // focused surface. Only already confirmed translation may follow it.
        // SAFETY: all User32 calls query scalar state on the owning viewer thread.
        unsafe {
            self.state.next_press.get() > previous
                && GetFocus() == self.surface
                && GetForegroundWindow() == self.hwnd
                && !IsZoomed(self.hwnd).as_bool()
                && !IsIconic(self.hwnd).as_bool()
                && self.state.modal_depth.get() == 0
                && matches!(GetCapture(), h if h.0.is_null() || h == self.surface)
        }
    }

    fn native_press_for(
        &self,
        press: u64,
        allow_drag_modifiers: bool,
        allow_maximized: bool,
    ) -> NativePress {
        let state = &self.state;
        let chorded = if allow_drag_modifiers {
            state.non_drag_chord.get()
        } else {
            state.chorded_press.get()
        };
        // SAFETY: the viewer's STA owns the HWND, child and native input queue.
        unsafe {
            if state.next_press.get() != press
                || chorded
                || GetFocus() != self.surface
                || GetForegroundWindow() != self.hwnd
                || (!allow_maximized && IsZoomed(self.hwnd).as_bool())
                || IsIconic(self.hwnd).as_bool()
                || state.modal_depth.get() != 0
            {
                return NativePress::Lost;
            }
            NativePress::classify(
                GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0,
                state.left_press.get().map(|(id, _)| id),
                press,
                GetCapture(),
                self.surface,
            )
        }
    }

    fn native_caption_press(&self, press: u64) -> NativePress {
        self.native_press_for(press, true, false)
    }

    fn native_press(&self, press: u64) -> NativePress {
        self.native_press_for(press, false, false)
    }

    pub fn observe_drag(
        &self,
        hit: RequestId,
        press: u64,
        epoch: u64,
        origin: crate::drag::PressOrigin,
        header: &VideoHeader,
    ) -> Option<SourceDrag> {
        let source = MappedPointerPoint {
            attachment: header.attachment,
            mapping_id: header.mapping_id,
            point: origin.image,
        };
        self.observe_source(Gesture::root(hit, press, epoch, origin, source), header)
    }

    pub fn observe_mapped_drag(
        &self,
        contact: u64,
        epoch: u64,
        button: anyremote_input::Button,
        origin: crate::drag::PressOrigin,
        over: MappedPointerPoint,
        header: &VideoHeader,
    ) -> Option<SourceDrag> {
        self.observe_source(
            Gesture::mapped_pending(contact, epoch, button, origin, over),
            header,
        )
    }

    fn observe_source(&self, gesture: Gesture, header: &VideoHeader) -> Option<SourceDrag> {
        let (window, _, _) = header.mapping.window()?;
        // A background frame can identify the pressed pixel before BeginClick
        // activates the remote root. Geometry feedback still requires root().
        let geometry = presented_root(&header.mapping, window)?;
        let local = outer(self.hwnd)?;
        let (monitor, dpi) = display(self.hwnd);
        let origin = gesture.origin();
        if monitor.0.is_null()
            || dpi == 0
            || self.source_crop(header).size != origin.pixels
            || self.size().ok()? != origin.extent
        {
            return None;
        }
        // SAFETY: read-only maximized query on our GUI-thread HWND.
        let was_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        Some(SourceDrag {
            gesture,
            header: header.clone(),
            attachment: header.attachment,
            window,
            last_landing_attachment: None,
            source: geometry.clone(),
            local,
            last_local: local,
            monitor,
            dpi,
            confirmed: BTreeMap::new(),
            applied: header.mapping_id,
            position_revision: geometry.position_revision,
            translation: None,
            remote_restore: None,
            system_move_size: false,
            was_maximized,
            unmaximized_remote: false,
            awaiting_foreground: true,
            caption_offered: false,
            local_caption: false,
            follow: true,
            release_deadline: None,
        })
    }

    pub fn follow_drag(&self, drag: &mut SourceDrag, header: &VideoHeader) -> bool {
        if drag.local_caption {
            // Later source translations can settle against its work area
            // while the local monitor still has room. They never reposition
            // this HWND once it follows the grip.
            return header.attachment == drag.attachment
                && root(&header.mapping, drag.window).is_some();
        }
        if drag
            .release_deadline
            .is_some_and(|end| Instant::now() >= end)
            || display(self.hwnd) != (drag.monitor, drag.dpi)
            || outer(self.hwnd) != Some(drag.last_local)
            || !self
                .state
                .mapped_view
                .get()
                .is_some_and(|m| m.attachment == drag.attachment)
        {
            return false;
        }
        if drag.was_maximized {
            // While maximized, never project source moves onto the zoomed HWND;
            // keep observation alive only so a remote drag-to-restore can hand
            // off cleanly to the local native caption move loop.
            return drag.release_deadline.is_none()
                && self.native_press_for(drag.contact(), true, true) == NativePress::Held;
        }
        let newer = self.newer_surface_press(drag.contact());
        match (
            drag.release_deadline.is_some(),
            self.native_press_for(drag.contact(), drag.preserves_drag_modifiers(), false),
        ) {
            (false, NativePress::Held) | (true, NativePress::Released) => (),
            // The physical button may already be up before WM_LBUTTONUP is dispatched,
            // or before the client consumes that event. Wait without writing the HWND.
            (false, NativePress::AwaitingButtonUp | NativePress::Released) => return true,
            // Physical events can already be in our queue. While held we
            // cannot project either gesture on this evidence. After UP the
            // old press may update placement without granting any input.
            (false, NativePress::Lost) if newer => return true,
            (true, NativePress::Lost) if newer => (),
            _ => return false,
        }
        match drag.frame(header) {
            Follow::Wait => true,
            Follow::End => false,
            Follow::Apply(to) if to == drag.last_local => true,
            Follow::Apply(to) if newer && size(to) != size(drag.last_local) => false,
            Follow::Apply(to) => {
                let Some(next_monitor) = self.apply_source_bounds(
                    drag.attachment,
                    drag.monitor,
                    drag.dpi,
                    drag.last_local,
                    to,
                ) else {
                    return false;
                };
                drag.monitor = next_monitor;
                drag.last_local = to;
                true
            }
        }
    }

    fn apply_source_bounds(
        &self,
        attachment: u64,
        monitor: HMONITOR,
        dpi: u32,
        before: [i32; 4],
        to: [i32; 4],
    ) -> Option<HMONITOR> {
        let [width, height] = size(to)?;
        let bounds = RECT {
            left: to[0],
            top: to[1],
            right: to[2],
            bottom: to[3],
        };
        let resize = size(before) != Some([width, height]);
        let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
        if !resize {
            flags |= SWP_NOSIZE;
        }
        // SAFETY: move only this viewer's HWND across valid same-DPI monitors.
        // User32 dispatches nested WM_SIZE on this thread. Layout of the video
        // child proceeds normally, but this source write must not negotiate a viewport.
        let next_monitor = unsafe {
            let target_monitor = MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL);
            if monitor.0.is_null() || target_monitor.0.is_null() {
                return None;
            }
            if resize && target_monitor != monitor {
                return None;
            }
            let previous = self.state.exact_video_resize.replace(true);
            let result = SetWindowPos(self.hwnd, None, to[0], to[1], width, height, flags);
            self.state.exact_video_resize.set(previous);
            let landed_monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONULL);
            if result.is_err()
                || landed_monitor.0.is_null()
                || (resize && landed_monitor != monitor)
                || GetDpiForWindow(self.hwnd) != dpi
            {
                return None;
            }
            landed_monitor
        };
        if resize {
            let mut view = self
                .state
                .mapped_view
                .get()
                .filter(|v| v.attachment == attachment)?;
            let viewport = self.local_viewport(attachment)?;
            view.last_viewport = Some(viewport);
            self.state.mapped_view.set(Some(view));
        }
        (outer(self.hwnd) == Some(to)).then_some(next_monitor)
    }
}

fn at_top_edge(bounds: RECT, [x, y]: [i32; 2]) -> bool {
    x >= bounds.left && x < bounds.right && y == bounds.top
}

#[cfg(test)]
impl SourceDrag {
    pub(crate) fn test_press() -> Self {
        let sample = crate::test_support::header(1, 1);
        let source = sample.mapping.window().unwrap().1.clone();
        let origin = crate::drag::PressOrigin {
            screen: [-550, 72],
            local: [27, 36],
            image: [18, 24],
            pixels: [100, 100],
            extent: [150, 150],
        };
        SourceDrag {
            gesture: Gesture::root(
                RequestId::new(2).unwrap(),
                10,
                4,
                origin,
                MappedPointerPoint {
                    attachment: 10,
                    mapping_id: sample.mapping_id,
                    point: origin.image,
                },
            ),
            header: sample,
            attachment: 10,
            window: 20,
            last_landing_attachment: None,
            source,
            local: [30, 10, 194, 192],
            last_local: [30, 10, 194, 192],
            monitor: HMONITOR::default(),
            dpi: 144,
            confirmed: BTreeMap::new(),
            applied: 0,
            position_revision: 0,
            translation: None,
            remote_restore: None,
            system_move_size: false,
            was_maximized: false,
            unmaximized_remote: false,
            awaiting_foreground: false,
            caption_offered: false,
            local_caption: false,
            follow: true,
            release_deadline: None,
        }
    }

    fn queue(&mut self, point: [i32; 2], over: Option<MappedPointerPoint>) {
        self.gesture.queue_point(point, over);
    }

    pub(crate) fn test_source_for_header(
        hit: RequestId,
        contact: u64,
        epoch: u64,
        screen: [i32; 2],
        image: [i32; 2],
        header: &VideoHeader,
    ) -> Self {
        let (window, source, _) = header.mapping.window().expect("window header");
        let origin = crate::drag::PressOrigin {
            screen,
            local: image,
            image,
            pixels: header.size,
            extent: header.size,
        };
        SourceDrag {
            gesture: Gesture::root(
                hit,
                contact,
                epoch,
                origin,
                MappedPointerPoint {
                    attachment: header.attachment,
                    mapping_id: header.mapping_id,
                    point: image,
                },
            ),
            header: header.clone(),
            attachment: header.attachment,
            window,
            last_landing_attachment: None,
            source: source.clone(),
            local: source.window,
            last_local: source.window,
            monitor: HMONITOR::default(),
            dpi: 96,
            confirmed: BTreeMap::new(),
            applied: header.mapping_id,
            position_revision: source.position_revision,
            translation: None,
            remote_restore: None,
            system_move_size: true,
            was_maximized: false,
            unmaximized_remote: false,
            awaiting_foreground: false,
            caption_offered: false,
            local_caption: false,
            follow: true,
            release_deadline: None,
        }
    }

    pub(crate) fn test_mapped(
        down: RequestId,
        contact: u64,
        epoch: u64,
        origin: crate::drag::PressOrigin,
        source: MappedPointerPoint,
    ) -> Self {
        let mut press = Self::test_press();
        press.gesture = Gesture::mapped(
            down,
            contact,
            epoch,
            anyremote_input::Button::Left,
            origin,
            source,
        );
        press.attachment = source.attachment;
        press
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_host_ordering_this_press_can_receive_up_before_the_final_move_reply() {
        for ordered in [false, true] {
            let mut drag = SourceDrag::test_press();
            assert!(drag.promote(RequestId::new(5).unwrap(), ordered, true, vec![], false));
            let ids: Vec<_> = (10..15).map(|n| RequestId::new(n).unwrap()).collect();
            for id in &ids[..4] {
                drag.sent(*id);
            }
            drag.queue([45, 66], None);
            assert!(drag.next(false).is_none());
            assert_eq!(drag.next(true).unwrap().1.point, [45, 66]);
            drag.sent(ids[4]);
            assert_eq!(
                drag.release_dependencies(),
                if ordered { vec![] } else { ids }
            );
            assert!(drag.release_dependencies().is_empty());
        }
    }

    #[test]
    fn gap_and_return_survive_credit_stalls_even_at_the_same_pixel() {
        let mut d = SourceDrag::test_press();
        let down = RequestId::new(6).unwrap();
        let source = MappedPointerPoint {
            attachment: d.attachment,
            mapping_id: 8,
            point: [12, 19],
        };
        let other = MappedPointerPoint {
            attachment: source.attachment + 1,
            ..source
        };
        assert!(d.landing(Some(source)).is_none());
        assert!(d.promote(down, true, false, vec![], false));
        for i in 7..11 {
            d.sent(RequestId::new(i).unwrap());
        }
        for over in [Some(source), Some(other), None, Some(source)] {
            d.queue([12, 19], over);
            assert!(d.next(false).is_none());
        }
        for over in [Some(source), None, Some(source)] {
            let (_, motion) = d.next(true).unwrap();
            assert_eq!(
                motion.landing,
                Some(PointerGestureSample { press: down, over })
            );
        }
        assert!(d.next(true).is_none());
        // Physical UP can be outside without another dispatched move.
        assert_eq!(
            d.landing(None),
            Some(PointerGestureSample {
                press: down,
                over: None
            })
        );
    }

    #[test]
    fn ordered_drag_keeps_each_destination_pixel_separate_from_signed_source_motion() {
        let mut drag = SourceDrag::test_press();
        let down = RequestId::new(8).unwrap();
        let a = MappedPointerPoint {
            attachment: drag.attachment,
            mapping_id: 10,
            point: [18, 14],
        };
        let b = MappedPointerPoint {
            attachment: a.attachment + 1,
            mapping_id: 32,
            point: [19, 8],
        };
        drag.bind_landing(down, vec![a.attachment, b.attachment]);
        for (point, over) in [
            ([18, 14], Some(a)),
            ([1350, -22], None),
            ([1985, -200], Some(b)),
        ] {
            drag.queue(point, over);
        }
        for (point, over) in [
            ([18, 14], Some(a)),
            ([1350, -22], None),
            ([1985, -200], Some(b)),
        ] {
            let (_, motion) = drag.next(true).unwrap();
            assert_eq!(motion.point, point);
            assert_eq!(
                motion.landing,
                Some(PointerGestureSample { press: down, over })
            );
        }
        let hidden = MappedPointerPoint {
            attachment: b.attachment + 1,
            ..b
        };
        assert_eq!(drag.landing(Some(hidden)), drag.landing(None));
        assert_eq!(drag.landing(Some(b)).unwrap().over, Some(b));
    }

    #[test]
    fn outside_up_supplies_its_own_last_motion_and_signed_release_point() {
        let mut drag = SourceDrag::test_press();
        let edge = [0, 0];
        let screen = [-610, 12];
        let physical = drag.gesture.origin().point(screen).unwrap();
        assert!(physical.into_iter().all(|axis| axis < 0));
        assert_eq!(
            drag.finish_motion(drag.contact() + 1, screen, None, edge),
            None
        );
        assert!(drag.next(true).is_none());
        let down = RequestId::new(8).unwrap();
        drag.bind_landing(down, vec![drag.attachment]);
        assert_eq!(
            drag.finish_motion(drag.contact(), screen, None, edge),
            Some(physical)
        );
        let (_, last) = drag.next(true).unwrap();
        assert_eq!(last.point, physical);
        assert_eq!(
            last.landing,
            Some(PointerGestureSample {
                press: down,
                over: None
            })
        );
        assert!(drag.next(true).is_none());
        let mut legacy = SourceDrag::test_press();
        assert_eq!(
            legacy.finish_motion(legacy.contact(), screen, None, edge),
            Some(edge)
        );
        assert_eq!(legacy.next(true).unwrap().1.point, physical);
    }

    #[test]
    fn stationary_up_reports_the_new_landing_without_a_synthetic_move() {
        let mut drag = SourceDrag::test_press();
        let other = MappedPointerPoint {
            attachment: 22,
            mapping_id: 8,
            point: [31, 16],
        };
        drag.bind_landing(
            RequestId::new(8).unwrap(),
            vec![drag.attachment, other.attachment],
        );
        let screen = [-490, 132];
        assert!(drag.move_at(drag.contact(), screen, None));
        let (_, sample) = drag.next(true).unwrap();
        assert_eq!(
            drag.finish_motion(drag.contact(), screen, Some(other), [99, 25]),
            Some(sample.point)
        );
        assert!(drag.next(true).is_none());
        assert_eq!(drag.landing(Some(other)).unwrap().over, Some(other));
    }

    #[test]
    fn a_drag_returning_to_its_first_pixel_replays_the_turn_before_up() {
        let mut drag = SourceDrag::test_press();
        for id in 1..=4 {
            drag.sent(RequestId::new(id).unwrap());
        }
        for x in (0..=80).chain((0..80).rev()) {
            drag.queue([x, 11], None);
            assert!(drag.next(false).is_none());
        }
        let mut points = Vec::new();
        while let Some((_, step)) = drag.next(true) {
            points.push(step.point);
        }
        assert_eq!(points, [[0, 11], [80, 11], [0, 11]]);
    }
    #[test]
    fn a_translated_window_cannot_double_the_distance_of_a_held_press() {
        let mut drag = SourceDrag::test_press();
        assert_eq!(
            drag.destination([20, 20, 120, 120]),
            Some([60, 40, 224, 222])
        );
        drag.last_local = [60, 40, 224, 222];
        assert_eq!(
            drag.destination([40, 40, 140, 140]),
            Some([90, 70, 254, 252])
        );
        assert_eq!(drag.destination([0, 0, 100, 100]), Some(drag.local));
        assert_eq!(
            drag.original_point(10, Some([-490, 132])),
            Some((drag.hit().unwrap(), [58, 64]))
        );
        assert!(drag.original_point(11, Some([-490, 132])).is_none());
    }

    #[test]
    fn caption_grip_uses_local_screen_and_scales_only_the_grip() {
        let rect = [-1210, 90, -420, 610];
        let down = [-1110, 110];
        assert_eq!(
            caption_position(rect, down, 96, [2900, -15], 96),
            Some([2800, -35])
        );
        assert_eq!(
            caption_position(rect, down, 96, [2900, -15], 144),
            Some([2750, -45])
        );
        assert_eq!(
            caption_position(rect, down, 96, down, 96),
            Some([-1210, 90])
        );
        assert_eq!(caption_position(rect, down, 96, [i32::MIN, 0], 192), None);
    }

    #[test]
    fn caption_snap_uses_the_physical_top_of_the_monitor_under_the_release() {
        let bounds = RECT {
            left: 3840,
            top: 450,
            right: 7680,
            bottom: 2610,
        };
        assert!(at_top_edge(bounds, [3840, 450]));
        assert!(at_top_edge(bounds, [7679, 450]));
        assert!(!at_top_edge(bounds, [7680, 450]));
        assert!(!at_top_edge(bounds, [4700, 451]));
        assert!(!at_top_edge(bounds, [4700, 0]));
    }

    #[test]
    fn cold_caption_waits_for_both_foreground_observations_across_repaints() {
        let mut press = SourceDrag::test_press();
        let mut frame = crate::test_support::header(7, 1);
        crate::test_support::surfaces(&mut frame)[0].foreground = false;
        press.awaiting_foreground = true;
        assert!(press.awaits_foreground_frame(&frame, false));
        assert!(!press.awaiting_caption_projection());
        let mut changed = frame.clone();
        changed.mapping_id += 1;
        assert!(press.awaits_foreground_frame(&changed, true));
        changed.attachment += 1;
        assert!(!press.awaits_foreground_frame(&changed, false));
        crate::test_support::surfaces(&mut frame)[0].foreground = true;
        assert!(press.awaits_foreground_frame(&frame, false));
        assert!(!press.awaits_foreground_frame(&frame, true));
        assert!(!press.awaits_foreground_frame(&frame, false));
    }

    #[test]
    fn only_a_live_caption_offer_can_enable_independent_placement() {
        let mut d = SourceDrag::test_press();
        let mut window = crate::test_support::window(true, 1);
        window.window_id = d.window;
        window.geometry = d.source.clone();
        window.geometry.position_revision += 1;
        window.geometry.window = [12, 0, 112, 100];
        window.geometry.client = window.geometry.window;
        let mut event = ServerEvent::WindowChanged {
            window,
            root_translation: Some(anyremote_session::RootTranslation {
                press: d.hit().unwrap(),
                attachment: d.attachment,
                caption_drag: true,
            }),
        };
        assert!(d.observe(&event));
        // A picture may already have set this exact position revision.
        d.position_revision += 1;
        assert!(d.observe(&event));
        let ServerEvent::WindowChanged {
            root_translation: Some(tag),
            ..
        } = &mut event
        else {
            unreachable!()
        };
        tag.caption_drag = false;
        assert!(!d.observe(&event));
        d.local_caption = true;
        assert!(
            !d.release(d.contact(), Instant::now()),
            "a late source frame must not pull the local window back"
        );
        d.local_caption = false;
        assert!(d.release(d.contact(), Instant::now()));
        let ServerEvent::WindowChanged {
            root_translation: Some(tag),
            ..
        } = &mut event
        else {
            unreachable!()
        };
        tag.caption_drag = true;
        assert!(
            !d.observe(&event),
            "a release receipt cannot begin following the pointer"
        );
    }
    #[test]
    fn movement_marks_are_bounded_and_cannot_cross_pressed_window_or_attachment() {
        let mut drag = SourceDrag::test_press();
        let mapped = crate::test_support::header(1, 1);
        let event = |id, attachment, hit| ServerEvent::Mapping {
            attachment,
            mapping_id: id,
            root_drag: hit,
            root_resize: None,
            mapping: mapped.mapping.clone(),
            size: mapped.size,
        };
        drag.observe(&event(1, 99, Some(drag.hit().unwrap())));
        drag.observe(&event(1, 10, RequestId::new(7)));
        assert!(drag.confirmed.is_empty());
        for i in 1..=65 {
            drag.observe(&event(i, 10, Some(drag.hit().unwrap())));
        }
        assert_eq!(drag.confirmed.len(), 32);
        assert!(!drag.confirmed.contains_key(&33));
        assert_eq!(drag.confirmed[&65].geometry.window, [0, 0, 100, 100]);
    }

    fn frame(id: u64, rect: [i32; 4]) -> VideoHeader {
        let mut h = crate::test_support::header(id, 1);
        let ViewMapping::Window {
            geometry, surfaces, ..
        } = &mut h.mapping
        else {
            unreachable!()
        };
        geometry.window = rect;
        geometry.client = rect;
        geometry.layout_revision = id;
        geometry.capture_origin = [rect[0], rect[1]];
        surfaces[0].geometry = geometry.clone();
        h.size = size(rect).unwrap().map(|n| n as u32);
        h
    }

    fn marked(h: &VideoHeader, drag: &SourceDrag) -> ServerEvent {
        ServerEvent::Mapping {
            attachment: h.attachment,
            mapping_id: h.mapping_id,
            root_drag: None,
            root_resize: Some(drag.hit().unwrap()),
            mapping: h.mapping.clone(),
            size: h.size,
        }
    }

    #[test]
    fn only_the_bound_press_can_bridge_the_two_up_deliveries() {
        let mut handles = [0u8; 2];
        let surface = HWND(std::ptr::from_mut(&mut handles[0]).cast());
        let other = HWND(std::ptr::from_mut(&mut handles[1]).cast());
        let press = |down, held, capture| NativePress::classify(down, held, 7, capture, surface);
        assert_eq!(press(true, Some(7), surface), NativePress::Held);
        assert_eq!(
            press(false, Some(7), surface),
            NativePress::AwaitingButtonUp
        );
        assert_eq!(press(false, None, HWND::default()), NativePress::Released);
        assert_eq!(press(false, Some(8), surface), NativePress::Lost);
        assert_eq!(press(true, None, HWND::default()), NativePress::Lost);
        assert_eq!(press(false, None, other), NativePress::Lost);
    }

    #[test]
    fn native_translation_precedes_video_and_an_older_frame_cannot_move_the_viewer_back() {
        let mut d = SourceDrag::test_press();
        let old = crate::test_support::header(1, 1);
        let mut window = crate::test_support::window(true, 1);
        window.window_id = d.window;
        window.geometry = d.source.clone();
        window.geometry.window = [44, 22, 144, 122];
        window.geometry.client = window.geometry.window;
        window.geometry.position_revision += 2;
        let event = |press| ServerEvent::WindowChanged {
            window: window.clone(),
            root_translation: Some(anyremote_session::RootTranslation {
                attachment: d.attachment,
                press,
                caption_drag: false,
            }),
        };
        let unrelated = event(RequestId::new(99).unwrap());
        let actual = event(d.hit().unwrap());
        d.observe(&unrelated);
        assert!(!d.moving_window());
        assert!(matches!(d.frame(&old), Follow::Wait));
        d.observe(&actual);
        assert!(matches!(d.frame(&old), Follow::Apply([96, 43, 260, 225])));
        let stale = ServerEvent::Mapping {
            root_drag: Some(d.hit().unwrap()),
            root_resize: None,
            attachment: d.attachment,
            mapping_id: old.mapping_id,
            mapping: old.mapping.clone(),
            size: old.size,
        };
        d.observe(&stale);
        assert!(matches!(d.frame(&old), Follow::Wait));
        d.observe(&actual);
        assert!(matches!(d.frame(&old), Follow::Wait));
        assert!(d.moving_window());
        assert!(d.release(d.contact(), Instant::now()));
        assert!(!d.moving_window());
    }

    #[test]
    fn resize_requires_the_same_press_and_an_unambiguous_active_root() {
        let mut d = SourceDrag::test_press();
        let h = frame(7, [-20, 0, 100, 100]);
        let mut unrelated = marked(&h, &d);
        if let ServerEvent::Mapping { root_resize, .. } = &mut unrelated {
            *root_resize = RequestId::new(99);
        }
        d.observe(&unrelated);
        let mut ambiguous = marked(&h, &d);
        if let ServerEvent::Mapping { root_drag, .. } = &mut ambiguous {
            *root_drag = Some(d.hit().unwrap());
        }
        d.observe(&ambiguous);
        assert!(!d.moving_window());
        assert!(matches!(d.frame(&h), Follow::Wait));
        let mut reject = |header: &VideoHeader| {
            d.observe(&marked(header, &d));
            assert!(d.confirmed.is_empty());
            assert!(matches!(d.frame(header), Follow::End));
        };
        let mut other_attachment = h.clone();
        other_attachment.attachment += 1;
        reject(&other_attachment);
        let mut variant = |change: fn(&mut Vec<anyremote_session::media::SurfaceMapping>)| {
            let mut invalid = h.clone();
            let ViewMapping::Window { surfaces, .. } = &mut invalid.mapping else {
                unreachable!()
            };
            change(surfaces);
            reject(&invalid);
        };
        variant(|surfaces| surfaces[0].foreground = false);
        variant(|surfaces| surfaces[0].enabled = false);
        variant(|surfaces| surfaces.push(surfaces[0].clone()));
        d.observe(&marked(&h, &d));
        assert!(d.moving_window());
        let mut wrong_size = h;
        wrong_size.size[0] -= 1;
        assert!(matches!(d.frame(&wrong_size), Follow::End));
    }

    #[test]
    fn an_owned_popup_in_front_does_not_erase_a_confirmed_root_move() {
        let mut d = SourceDrag::test_press();
        let mut h = frame(7, [10, 20, 110, 120]);
        let (window, _, _) = h.mapping.window().unwrap();
        let ViewMapping::Window {
            geometry, surfaces, ..
        } = &mut h.mapping
        else {
            unreachable!()
        };
        geometry.layout_revision = d.source.layout_revision;
        surfaces[0].geometry = geometry.clone();
        let mut popup = surfaces[0].clone();
        popup.window_id = window + 1;
        popup.foreground = false;
        popup.geometry.window = [20, 30, 40, 50];
        popup.geometry.client = popup.geometry.window;
        surfaces.insert(0, popup);
        let mut mark = marked(&h, &d);
        if let ServerEvent::Mapping {
            root_drag,
            root_resize,
            ..
        } = &mut mark
        {
            *root_drag = root_resize.take();
        }
        d.observe(&mark);
        assert!(matches!(d.frame(&h), Follow::Apply([45, 40, 209, 222])));
        assert!(matches!(d.frame(&h), Follow::Wait));
    }

    #[test]
    fn four_physical_edges_use_the_original_anchor_and_only_matching_presentations() {
        let mut d = SourceDrag::test_press();
        let left = frame(2, [-14, 0, 100, 100]);
        assert!(matches!(d.frame(&left), Follow::Wait));
        d.observe(&marked(&left, &d));
        assert!(matches!(d.frame(&left), Follow::Apply([9, 10, 194, 192])));
        let right = frame(3, [0, 0, 121, 100]);
        d.observe(&marked(&right, &d));
        assert!(matches!(d.frame(&right), Follow::Apply([30, 10, 225, 192])));
        let top = frame(4, [0, -6, 100, 100]);
        d.observe(&marked(&top, &d));
        assert!(matches!(d.frame(&top), Follow::Apply([30, 1, 194, 192])));
        let bottom = frame(5, [0, 0, 100, 114]);
        d.observe(&marked(&bottom, &d));
        assert!(matches!(
            d.frame(&bottom),
            Follow::Apply([30, 10, 194, 213])
        ));
        d.observe(&marked(&left, &d));
        assert!(matches!(d.frame(&left), Follow::Wait));
        let mismatch = frame(6, [2, 2, 120, 120]);
        d.observe(&marked(&mismatch, &d));
        assert!(matches!(d.frame(&frame(6, [0, 0, 120, 120])), Follow::End));
        assert!(d.destination([1, 0, 0, 100]).is_none());
        assert!(d.destination([0, 0, i32::MAX, i32::MAX]).is_none());
    }

    #[test]
    fn a_newly_presented_destination_keeps_its_own_frame_without_a_layout_receipt() {
        let mut drag = SourceDrag::test_press();
        let b = MappedPointerPoint {
            attachment: drag.attachment + 1,
            mapping_id: 29,
            point: [36, 21],
        };
        drag.bind_landing(RequestId::new(11).unwrap(), vec![]);
        assert_eq!(drag.landing(Some(b)).unwrap().over, None);
        let mut presented = SourceDrag::test_press();
        assert!(presented.promote(RequestId::new(11).unwrap(), true, true, vec![], false));
        assert_eq!(presented.landing(Some(b)).unwrap().over, Some(b));
        assert_eq!(presented.landing(None).unwrap().over, None);
    }

    #[test]
    fn short_resize_only_accepts_the_bound_final_geometry_after_up_without_sending_input() {
        let mut d = SourceDrag::test_press();
        let now = Instant::now();
        assert!(!d.release(d.contact(), now));
        d.queue([320, 24], None);
        assert!(!d.release(d.contact() + 1, now));
        assert!(d.release(d.contact(), now));
        let deadline = d.release_deadline().unwrap();
        assert!(deadline > now && deadline <= now + Duration::from_secs(2));
        d.queue([400, 22], None);
        assert!(d.next(true).is_none());
        assert!(d.original_point(d.contact(), Some([300, 20])).is_none());
        let last = frame(9, [0, 0, 100, 100]); // returned to the DOWN dimensions
        assert!(matches!(d.frame(&last), Follow::Wait));
        let mut movement = marked(&last, &d);
        if let ServerEvent::Mapping {
            root_drag,
            root_resize,
            ..
        } = &mut movement
        {
            *root_drag = root_resize.take();
        }
        d.observe(&movement);
        assert!(d.confirmed.is_empty());
        d.observe(&marked(&last, &d));
        assert!(matches!(d.frame(&last),Follow::Apply(r) if r==d.local));
    }

    #[test]
    fn static_pixels_follow_a_confirmed_translation_once_while_resizes_wait_for_their_pixels() {
        let mut d = SourceDrag::test_press();
        let old = crate::test_support::header(1, 1);
        let mut moved = old.clone();
        moved.mapping_id = 9;
        let g = crate::test_support::geometry(&mut moved);
        g.window = [-10, 20, 90, 120];
        g.client = g.window;
        g.capture_origin = [-10, 20];
        g.position_revision += 1;
        let g = g.clone();
        crate::test_support::surfaces(&mut moved)[0].geometry = g;
        let mut mark = marked(&moved, &d);
        if let ServerEvent::Mapping {
            root_drag,
            root_resize,
            ..
        } = &mut mark
        {
            *root_drag = root_resize.take();
        }
        d.observe(&mark);
        assert!(matches!(d.frame(&old), Follow::Apply([15, 40, 179, 222])));
        assert!(matches!(d.frame(&moved), Follow::Wait));
        let changed = frame(10, [-10, 20, 110, 120]);
        d.observe(&marked(&changed, &d));
        assert!(matches!(d.frame(&moved), Follow::Wait));
        assert!(matches!(d.frame(&changed), Follow::Apply(_)));
    }

    #[test]
    fn released_move_follows_its_presented_position_in_either_delivery_order() {
        for mark_before_up in [false, true] {
            let mut d = SourceDrag::test_press();
            let mut last = crate::test_support::header(7, 2);
            let ViewMapping::Window {
                geometry, surfaces, ..
            } = &mut last.mapping
            else {
                unreachable!()
            };
            geometry.window = [44, 22, 144, 122];
            geometry.client = geometry.window;
            geometry.capture_origin = [44, 22];
            geometry.position_revision += 1;
            surfaces[0].geometry = geometry.clone();
            let mark = |hit| ServerEvent::Mapping {
                root_drag: hit,
                root_resize: None,
                attachment: last.attachment,
                mapping_id: last.mapping_id,
                mapping: last.mapping.clone(),
                size: last.size,
            };
            d.queue([62, 46], None);
            if mark_before_up {
                d.observe(&mark(Some(d.hit().unwrap())));
            }
            assert!(d.release(d.contact(), Instant::now()));
            if !mark_before_up {
                d.observe(&mark(None));
                d.observe(&mark(RequestId::new(99)));
                assert!(matches!(d.frame(&last), Follow::Wait));
                d.observe(&mark(Some(d.hit().unwrap())));
            }
            assert!(matches!(d.frame(&last), Follow::Apply([96, 43, 260, 225])));
            d.observe(&mark(Some(d.hit().unwrap())));
            assert!(matches!(d.frame(&last), Follow::Wait));
            d.queue([63, 47], None);
            assert!(d.next(true).is_none());
        }
    }

    #[test]
    fn source_resize_on_an_owned_hwnd_does_not_request_a_viewport_or_reset_input() {
        let _class = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let source = crate::test_support::window(true, 1);
        viewer.configure_mapping(10, &source).unwrap();
        drain();
        let before = outer(viewer.hwnd).unwrap();
        let [w, h] = size(before).unwrap();
        let to = [
            before[0] - 10,
            before[1] - 8,
            before[2] + 21,
            before[3] + 14,
        ];
        // SAFETY: all operations are on this hidden, never-activated test window.
        unsafe {
            let monitor = MonitorFromWindow(viewer.hwnd, MONITOR_DEFAULTTONULL);
            let dpi = GetDpiForWindow(viewer.hwnd);
            assert!(
                viewer
                    .apply_source_bounds(10, monitor, dpi, before, to)
                    .is_some()
            );
            assert_eq!(outer(viewer.hwnd), Some(to));
            SendMessageW(viewer.hwnd, WM_SIZE, None, None);
            assert!(!drain().iter().any(|e| matches!(
                e,
                Event::Viewport { .. } | Event::Focus(_) | Event::WindowMode { .. }
            )));
            SetWindowPos(
                viewer.hwnd,
                None,
                before[0],
                before[1],
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .unwrap();
            assert!(
                drain()
                    .iter()
                    .any(|e| matches!(e, Event::Viewport { attachment: 10, .. }))
            );
            assert!(!IsWindowVisible(viewer.hwnd).as_bool());
        }
    }

    #[test]
    fn maximized_remote_source_move_distinguishes_caption_handoff_from_non_caption_restore() {
        let mut window = crate::test_support::window(true, 1);
        window.mode = Some(anyremote_session::WindowMode::Normal);
        window.geometry.layout_revision = 9;
        window.geometry.position_revision = 5;
        window.geometry.window = [200, 120, 800, 520];
        window.geometry.client = window.geometry.window;

        let make_event =
            |caption_drag, w: anyremote_session::WindowInfo| ServerEvent::WindowChanged {
                window: w,
                root_translation: Some(anyremote_session::RootTranslation {
                    attachment: 10,
                    press: RequestId::new(2).unwrap(),
                    caption_drag,
                }),
            };

        // Non-caption maximized drag (e.g. single-tab window drag): arms remote
        // restore without triggering local caption handoff / WM_CANCELMODE.
        let mut non_caption = SourceDrag::test_press();
        non_caption.was_maximized = true;
        assert!(!non_caption.observe(&make_event(false, window.clone())));
        assert!(non_caption.has_pending_remote_restore());
        assert!(!non_caption.awaiting_caption_projection());

        // Simulate applied remote restore and verify subsequent translations
        // apply even while the video header still carries the older maximized frame.
        let restored = non_caption.remote_restore.take().unwrap();
        non_caption.was_maximized = false;
        non_caption.unmaximized_remote = true;
        non_caption.source = restored;
        non_caption.position_revision = 5;
        non_caption.local = [200, 120, 800, 520];
        non_caption.last_local = non_caption.local;

        let mut moved = window.clone();
        moved.geometry.position_revision = 6;
        moved.geometry.window = [240, 150, 840, 550];
        moved.geometry.client = moved.geometry.window;
        assert!(!non_caption.observe(&make_event(false, moved)));
        let stale_header = crate::test_support::header(10, 1);
        assert!(matches!(non_caption.frame(&stale_header), Follow::Apply(_)));

        // Caption maximized drag (HTCAPTION): still requests local caption handoff.
        let mut caption = SourceDrag::test_press();
        caption.was_maximized = true;
        assert!(caption.observe(&make_event(true, window)));
        assert!(caption.awaiting_caption_projection());
        assert!(!caption.has_pending_remote_restore());
    }

    #[test]
    fn dpi_rounded_source_translation_follows_top_left_without_resizing_local_viewer() {
        let mut d = SourceDrag::test_press();
        let initial_size = size(d.local).unwrap();
        let mut window = crate::test_support::window(true, 1);
        window.window_id = d.window;
        window.geometry = d.source.clone();
        // Remote window moved (+16, +4) and grew +2px/+4px due to high-DPI rounding.
        window.geometry.window = [16, 4, 118, 108];
        window.geometry.client = window.geometry.window;
        window.geometry.layout_revision += 1;
        window.geometry.position_revision += 1;
        let event = ServerEvent::WindowChanged {
            window,
            root_translation: Some(anyremote_session::RootTranslation {
                attachment: d.attachment,
                press: d.hit().unwrap(),
                caption_drag: false,
            }),
        };
        assert!(!d.observe(&event));
        assert!(d.moving_window());
        // Video header also reflects the new slightly larger remote crop.
        let mut resized_header = frame(7, [16, 4, 118, 108]);
        resized_header.attachment = d.attachment;
        let Follow::Apply(bounds) = d.frame(&resized_header) else {
            panic!("expected Follow::Apply for DPI-rounded translation");
        };
        // Top-left shifts by scaled (+16*150/100=+24, +4*150/100=+6); local extent stays constant.
        assert_eq!(bounds[0], d.local[0] + 24);
        assert_eq!(bounds[1], d.local[1] + 6);
        assert_eq!(size(bounds).unwrap(), initial_size);
    }

    #[test]
    fn snap_edge_handoff_triggers_on_sides_shift_and_empty_top_only() {
        let monitor = RECT {
            left: 0,
            top: 0,
            right: 2880,
            bottom: 1920,
        };
        assert!(!at_snap_edge(monitor, [1440, 400], false, false));
        assert!(at_snap_edge(monitor, [1440, 400], true, true));
        assert!(at_snap_edge(monitor, [8, 400], false, false));
        assert!(at_snap_edge(monitor, [2870, 400], false, false));
        assert!(at_snap_edge(monitor, [1440, 4], false, false));
        // Maximized sibling mapped viewer covering top edge keeps tab merge intact.
        assert!(!at_snap_edge(monitor, [1440, 4], false, true));
    }

    #[test]
    fn source_drag_retains_self_contained_header_and_tracks_last_landing_attachment() {
        let mut d = SourceDrag::test_press();
        assert_eq!(d.header().attachment, d.attachment);
        assert_eq!(d.header().mapping_id, 1);
        assert_eq!(d.last_landing_attachment(), None);

        // Refreshing with a newer header for the same attachment updates it;
        // a different attachment's header is ignored.
        let mut newer = d.header().clone();
        newer.mapping_id = 42;
        d.refresh_header(&newer);
        assert_eq!(d.header().mapping_id, 42);

        let mut other = newer.clone();
        other.attachment = d.attachment + 1;
        other.mapping_id = 99;
        d.refresh_header(&other);
        assert_eq!(d.header().mapping_id, 42);

        // Moving over another mapped window records `last_landing_attachment`,
        // while moving back over self or empty space preserves that target.
        let sibling_landing = MappedPointerPoint {
            attachment: 2,
            mapping_id: 15,
            point: [80, 12],
        };
        assert!(d.move_at(d.contact(), [-540, 72], Some(sibling_landing)));
        assert_eq!(d.last_landing_attachment(), Some(2));
        assert!(d.move_at(d.contact(), [-530, 72], None));
        assert_eq!(d.last_landing_attachment(), Some(2));
    }
}
