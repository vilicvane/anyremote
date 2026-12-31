//! Route native input according to the owner of the physical press. Mouse
//! capture and the observed source-window geometry have independent lifetimes.
use super::*;
use std::{collections::VecDeque, time::Duration};
#[path = "client_pointer_mapped.rs"]
mod mapped;
pub(super) use mapped::MappedInput;

/// Maximum pipelined in-flight requests per streaming pointer lane (wheel /
/// hover / unfocused move), replacing 1-in-flight stop-and-wait lockstep so
/// 60–120 Hz Precision Touchpad scrolling stays smooth across 30–60 ms RTTs.
const MAX_STREAM_INPUT_IN_FLIGHT: usize = 8;
/// Coalesce cadence for streaming pointer lanes (120 Hz): the first sample
/// dispatches with 0 ms delay, while dense 250 Hz micro-ticks merge cleanly.
const STREAM_INPUT_COALESCE: Duration = Duration::from_millis(8);
/// Reserve headroom below `ClientCore`'s 256-request overflow limit so
/// coalesced streaming pointer lanes never trigger a queue-overflow disconnect.
const STREAM_INPUT_PENDING_LIMIT: usize = 240;

#[derive(Default)]
pub(super) struct StreamInputLane {
    in_flight: VecDeque<u64>,
    last_sent: Option<Instant>,
}

impl StreamInputLane {
    pub(super) fn clear(&mut self) {
        self.in_flight.clear();
        self.last_sent = None;
    }

    pub(super) fn acknowledge(&mut self, wire_id: u64) -> bool {
        if let Some(pos) = self.in_flight.iter().position(|&id| id == wire_id) {
            self.in_flight.remove(pos);
            true
        } else {
            false
        }
    }

    fn has_capacity(&self) -> bool {
        self.in_flight.len() < MAX_STREAM_INPUT_IN_FLIGHT
    }

    fn can_send(&self, now: Instant) -> bool {
        self.has_capacity()
            && self
                .last_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= STREAM_INPUT_COALESCE)
    }

    fn record_sent(&mut self, wire_id: u64, now: Instant) {
        self.in_flight.push_back(wire_id);
        self.last_sent = Some(now);
    }

    fn next_deadline(&self, has_pending: bool) -> Option<Instant> {
        if !has_pending || !self.has_capacity() {
            return None;
        }
        self.last_sent.map(|t| t + STREAM_INPUT_COALESCE)
    }
}

/// Two-axis signed wheel accumulator that coalesces high-frequency Precision
/// Touchpad micro-deltas while a single wheel request is in flight, preserving
/// exact total scroll distance and emitting the first tick with zero delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PendingWheel {
    pub(super) point: [i32; 2],
    vertical: i32,
    horizontal: i32,
}

impl PendingWheel {
    fn new(point: [i32; 2], delta: i16, horizontal: bool) -> Self {
        let mut wheel = Self {
            point,
            vertical: 0,
            horizontal: 0,
        };
        wheel.add(point, delta, horizontal);
        wheel
    }

    fn add(&mut self, point: [i32; 2], delta: i16, horizontal: bool) {
        self.point = point;
        let slot = if horizontal {
            &mut self.horizontal
        } else {
            &mut self.vertical
        };
        *slot = slot.saturating_add(i32::from(delta));
    }

    fn peek_axis(&self, horizontal: bool) -> Option<i16> {
        let slot = if horizontal {
            self.horizontal
        } else {
            self.vertical
        };
        if slot == 0 {
            return None;
        }
        Some(slot.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
    }

    fn consume_axis(&mut self, delta: i16, horizontal: bool) {
        let slot = if horizontal {
            &mut self.horizontal
        } else {
            &mut self.vertical
        };
        *slot -= i32::from(delta);
    }

    #[cfg(test)]
    fn take_axes(&mut self) -> ([i32; 2], Option<i16>, Option<i16>) {
        let vertical = self.peek_axis(false);
        if let Some(delta) = vertical {
            self.consume_axis(delta, false);
        }
        let horizontal = self.peek_axis(true);
        if let Some(delta) = horizontal {
            self.consume_axis(delta, true);
        }
        (self.point, vertical, horizontal)
    }

    fn is_empty(&self) -> bool {
        self.vertical == 0 && self.horizontal == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PendingHoverWheel {
    attachment: u64,
    mapping_id: u64,
    wheel: PendingWheel,
}

pub(super) struct CaptionSnap {
    attachment: u64,
    press: u64,
    monitor: windows::Win32::Graphics::Gdi::HMONITOR,
    stage: SnapStage,
}

/// Right-click probe inside the top caption band of a custom-frame mapped
/// window (`!system_caption`). Distinguishes empty title bar (opens local
/// system menu with "取消映射") from tabs/controls (forwarded to remote app).
pub(super) struct CaptionMenuProbe {
    pub(super) request: u64,
    pub(super) attachment: u64,
    pub(super) mapping_id: u64,
    pub(super) point: [i32; 2],
    pub(super) screen: [i32; 2],
    pub(super) deadline: Instant,
    pub(super) released: bool,
    pub(super) confirmed: bool,
}

#[derive(PartialEq, Eq)]
enum SnapStage {
    AwaitRelease,
    Sent(anyremote_session::RequestId),
    AwaitPlacement,
}

/// How the active pointer gesture interacts with remote text lease lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerTextPolicy {
    /// Pointer is idle; IME may freely open or remain open for the focused target.
    Ready,
    /// A click or hit-test is active inside content: keep an already-open text
    /// lease alive (avoiding TSF Close/Open churn on every click) while deferring
    /// any brand-new text lease Open until the press settles.
    KeepOpen,
    /// A native frame or window-move gesture owns the pointer: close any active
    /// text lease so local composition never collides with window movement.
    Close,
}

/// A pending arbitration owns its DOWN observation. The source keeps the input
/// route when projection of its native window geometry can no longer continue.
#[derive(Default)]
pub(super) enum PointerRoute {
    #[default]
    Direct,
    Hit {
        test: HitTest,
        source: Option<Box<viewer::SourceDrag>>,
    },
    Activating {
        test: HitTest,
        press: Box<viewer::SourceDrag>,
    },
    Native(HitTest),
    Mapped(Box<viewer::SourceDrag>),
    Source(Box<viewer::SourceDrag>),
}
impl PointerRoute {
    /// True once a request carrying native DOWN has been created. Pending hit
    /// and native-frame arbitration only owns a local physical press.
    pub(super) fn owns_delivered_press(&self) -> bool {
        match self {
            Self::Activating { .. } | Self::Mapped(_) => true,
            Self::Source(press) => press.release_deadline().is_none(),
            Self::Direct | Self::Hit { .. } | Self::Native(_) => false,
        }
    }

    /// Geometry may still follow the source for two seconds after physical UP.
    /// That observation no longer owns the keyboard or the local foreground.
    pub(super) fn holds_pointer_focus(&self) -> bool {
        match self {
            Self::Direct => false,
            Self::Source(press) => press.release_deadline().is_none(),
            _ => true,
        }
    }

    /// Ordinary clicks inside content must not tear down and reopen an already
    /// active text lease (which triggers TSF profile/hook churn mid-click), nor
    /// open a fresh text lease while a press is held. Native frame and window
    /// move gestures always close the lease until UP.
    pub(super) fn text_input_policy(&self) -> PointerTextPolicy {
        match self {
            Self::Direct => PointerTextPolicy::Ready,
            Self::Hit { .. } | Self::Activating { .. } => PointerTextPolicy::KeepOpen,
            Self::Native(_) => PointerTextPolicy::Close,
            Self::Source(press) | Self::Mapped(press) => {
                if press.moving_window() {
                    PointerTextPolicy::Close
                } else if self.owns_delivered_press() {
                    PointerTextPolicy::KeepOpen
                } else {
                    PointerTextPolicy::Ready
                }
            }
        }
    }

    pub(super) fn waiting(&self) -> Option<&HitTest> {
        match self {
            Self::Hit { test, .. } | Self::Activating { test, .. } | Self::Native(test) => {
                Some(test)
            }
            _ => None,
        }
    }
    fn source(&mut self) -> Option<&mut viewer::SourceDrag> {
        match self {
            Self::Source(press) => Some(press),
            _ => None,
        }
    }
    fn source_ref(&self) -> Option<&viewer::SourceDrag> {
        match self {
            Self::Source(press) => Some(press),
            _ => None,
        }
    }
    pub(super) fn source_header(&self) -> Option<&VideoHeader> {
        self.source_ref().map(viewer::SourceDrag::header)
    }
    pub(super) fn last_landing_attachment(&self) -> Option<u64> {
        self.source_ref()
            .and_then(viewer::SourceDrag::last_landing_attachment)
    }
    /// Both wire input routes can carry the same press-bound visual feedback.
    fn projection(&mut self) -> Option<&mut viewer::SourceDrag> {
        match self {
            Self::Mapped(press) | Self::Source(press) if press.follows_source() => Some(press),
            _ => None,
        }
    }

    /// Consume geometry once; an offer is useful only to the currently followed press.
    fn caption_offer(&mut self, event: &ServerEvent) -> Option<&mut viewer::SourceDrag> {
        let press = match self {
            Self::Source(press) | Self::Mapped(press) => press.as_mut(),
            _ => return None,
        };
        // Input and IME still need to observe a native move/size after
        // an external change stops its visual projection.
        (press.follows_source() && press.observe(event)).then_some(press)
    }

    /// Stop moving the local HWND while retaining the source's ownership of UP.
    fn stop_projection(&mut self) -> bool {
        let caption = self
            .projection()
            .is_some_and(|drag| drag.projects_caption());
        if let Self::Mapped(press) | Self::Source(press) = self {
            press.stop_following();
        }
        caption
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Source(press) => press.release_deadline(),
            _ => self.waiting().map(|test| test.deadline),
        }
    }
}

impl Client {
    /// Drop the local gesture owner and return only input which really exists
    /// on the remote side. Preflight failures before native DOWN must not send
    /// a synthetic Release; delivered presses and forwarded keys always do.
    pub(super) fn abandon_pointer_gesture(&mut self) -> Result<()> {
        let release = interruption_requires_release(
            self.released_input.is_some(),
            &self.pointer_route,
            &self.core.input,
        );
        self.cancel_pointer_gesture();
        if release {
            self.core.release(Instant::now())?;
        }
        Ok(())
    }

    pub(super) fn finish_caption_snap(&mut self) {
        let Some(snap) = self.caption_snap.as_ref() else {
            return;
        };
        if snap.stage != SnapStage::AwaitPlacement {
            return;
        }
        if self.view.attachment != Some(snap.attachment) || !self.core.remote_allowed() {
            self.caption_snap = None;
            return;
        }
        // In a twin workspace the source must occupy the released monitor
        // before User32 maximizes it. A layout ACK for an older grip is stale.
        if self.core.workspace_displays
            && self.core.mapped_window_layout
            && !self
                .views
                .layout
                .current_placement(snap.attachment, viewer::layout::revision())
        {
            return;
        }
        self.view
            .viewer
            .finish_caption_snap(snap.press, snap.monitor);
        self.caption_snap = None;
    }

    fn sent_caption_up(&mut self, source: u64, request: anyremote_session::RequestId) {
        if let Some(snap) = self.caption_snap.as_mut()
            && snap.attachment == source
            && snap.stage == SnapStage::AwaitRelease
        {
            snap.stage = SnapStage::Sent(request);
        }
    }
    pub(super) fn replay_pending_touch_pen(&mut self) -> Result<()> {
        let now = Instant::now();
        while self.pending_touch_replay.front().is_some_and(|(_, _, at)| {
            now.saturating_duration_since(*at) > Duration::from_millis(1_500)
        }) {
            self.pending_touch_replay.pop_front();
        }
        if self.core.switching.busy() || !self.core.pointer_input {
            return Ok(());
        }
        let Some(active_att) = self.view.attachment else {
            return Ok(());
        };
        if self.view.video.header().is_none() {
            return Ok(());
        }
        while self
            .pending_touch_replay
            .front()
            .is_some_and(|(att, _, _)| *att == active_att)
        {
            let (_, sample, _) = self
                .pending_touch_replay
                .pop_front()
                .expect("checked front");
            self.native_touch_pen(sample)?;
        }
        Ok(())
    }

    pub(super) fn native_touch_pen(&mut self, sample: viewer::PointerSample) -> Result<()> {
        if !self.core.pointer_input || !self.core.remote_allowed() {
            return Ok(());
        }
        if self.core.switching.busy() || !self.input_geometry_ready() {
            if let Some(att) = self.view.attachment
                && (sample.phase == anyremote_session::PointerPhase::Down
                    || self.pending_touch_replay.iter().any(|(a, _, _)| *a == att))
            {
                if self.pending_touch_replay.len() >= 32 {
                    self.pending_touch_replay.pop_front();
                }
                self.pending_touch_replay
                    .push_back((att, sample, Instant::now()));
            }
            return Ok(());
        }
        let Some(header) = self.view.video.header().cloned() else {
            return Ok(());
        };
        let point = sample
            .surface
            .in_frame(&header)
            .or_else(|| sample.surface.signed_in_frame(&header))
            .or_else(|| {
                // Allow continuing Update/Up/Cancel contacts across a frame
                // rollover or outside the exact mapping_id so a lifted finger
                // is never stranded.
                (!matches!(
                    sample.phase,
                    anyremote_session::PointerPhase::Down | anyremote_session::PointerPhase::Hover
                ))
                .then(|| sample.surface.fallback_point())
                .flatten()
            });
        let Some(point) = point else {
            return Ok(());
        };
        let contact = anyremote_session::PointerContact {
            id: sample.id,
            phase: sample.phase,
            point,
            contact_size: sample.contact_size,
            pressure: sample.pressure,
            tilt: sample.tilt,
            rotation: sample.rotation,
            pen_flags: sample.pen_flags,
        };
        let now = Instant::now();
        if !self.core.input.synchronized() && !self.core.input.pointer_epoch_active() {
            match sample.phase {
                anyremote_session::PointerPhase::Down | anyremote_session::PointerPhase::Hover => {
                    self.core
                        .begin_pointer(&header, sample.device, vec![contact], now)?;
                }
                _ => {}
            }
            return Ok(());
        }
        if matches!(
            sample.phase,
            anyremote_session::PointerPhase::Update | anyremote_session::PointerPhase::Hover
        ) && self.core.pending_input_count() >= 180
        {
            // Shed excess 240 Hz motion updates under extreme backlog without
            // ever dropping Down, Up, or Cancel transitions.
            return Ok(());
        }
        self.core
            .pointer_frame(&header, sample.device, vec![contact], now)?;
        Ok(())
    }

    pub(super) fn native_pointer(&mut self, event: viewer::Event) -> Result<()> {
        if let viewer::Event::Pointer(sample) = event {
            return self.native_touch_pen(sample);
        }
        if matches!(event, viewer::Event::Button(_, _, true)) {
            self.caption_snap = None;
        }
        if let Some(handled) = self.handle_caption_menu_event(&event)?
            && handled
        {
            return Ok(());
        }
        if matches!(event, viewer::Event::Button(_, _, true)) {
            self.flush_pending_before_press()?;
        }
        if let viewer::Event::Button(sample, Button::Right, true) = &event
            && self.try_start_caption_menu(*sample)?
        {
            return Ok(());
        }
        // Physical placement runs before either transport enqueues this sample.
        if let Some(drag) = self.pointer_route.projection()
            && drag.projects_caption()
        {
            let keep = match &event {
                viewer::Event::Move(sample) => self
                    .view
                    .viewer
                    .project_caption_sample(drag, *sample, false),
                viewer::Event::Button(sample, Button::Left, false) => {
                    if self.view.viewer.project_caption_sample(drag, *sample, true)
                        && let Some(attachment) = self.view.attachment
                        && let Some(monitor) = sample
                            .screen
                            .and_then(|p| self.view.viewer.caption_snap_monitor(p))
                    {
                        self.caption_snap = Some(CaptionSnap {
                            attachment,
                            press: sample.press,
                            monitor,
                            stage: SnapStage::AwaitRelease,
                        });
                    }
                    false
                }
                viewer::Event::Button(..) => false,
                _ => true,
            };
            if !keep {
                self.stop_pointer_projection();
            }
        }
        if self.routes_mapped_pointer() {
            return self.mapped_pointer_event(event);
        }
        self.ordinary_pointer(event)
    }

    pub(super) fn queue_unfocused_hover(
        &mut self,
        attachment: u64,
        header: &VideoHeader,
        sample: viewer::SurfacePoint,
    ) -> Result<()> {
        if !self.core.hover_pointer
            || !self.core.remote_allowed()
            || self.core.switching.busy()
            || self.core.input.has_pressed_buttons()
            || self.pointer_route.holds_pointer_focus()
            || self.released_input.is_some()
            || self.mapped_input.has_pending()
            || sample.buttons != 0
            || sample.contact != 0
            || header.attachment != attachment
        {
            return Ok(());
        }
        // In window mode, require a real unobstructed hit on this mapping's surface.
        if matches!(
            header.mapping,
            anyremote_session::media::ViewMapping::Window { .. }
        ) && !sample
            .landing
            .is_some_and(|landing| landing.attachment == attachment)
        {
            return Ok(());
        }
        let Some(point) = sample
            .in_frame(header)
            .filter(|p| in_view(*p, header.size, &header.mapping))
        else {
            return Ok(());
        };
        self.pending_focused_move = None;
        self.last_sent_focused_move = None;
        self.last_sent_hover = None;
        self.pending_hover = Some((attachment, header.mapping_id, point));
        self.flush_hover()
    }

    pub(super) fn send_unfocused_wheel(
        &mut self,
        attachment: u64,
        header: &VideoHeader,
        sample: viewer::SurfacePoint,
        delta: i16,
        horizontal: bool,
    ) -> Result<()> {
        if delta == 0
            || !self.core.hover_pointer
            || !self.core.remote_allowed()
            || self.core.switching.busy()
            || self.core.input.has_pressed_buttons()
            || self.pointer_route.holds_pointer_focus()
            || self.released_input.is_some()
            || self.mapped_input.has_pending()
            || sample.buttons != 0
            || sample.contact != 0
            || header.attachment != attachment
        {
            return Ok(());
        }
        if matches!(
            header.mapping,
            anyremote_session::media::ViewMapping::Window { .. }
        ) && !sample
            .landing
            .is_some_and(|landing| landing.attachment == attachment)
        {
            return Ok(());
        }
        let Some(point) = sample
            .in_frame(header)
            .filter(|p| in_view(*p, header.size, &header.mapping))
        else {
            return Ok(());
        };
        self.queue_hover_wheel_point(attachment, header.mapping_id, point, delta, horizontal)
    }

    fn queue_hover_wheel_point(
        &mut self,
        attachment: u64,
        mapping_id: u64,
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
    ) -> Result<()> {
        self.pending_focused_move = None;
        self.pending_hover = None;
        match &mut self.pending_hover_wheel {
            Some(pending) if pending.attachment == attachment => {
                pending.mapping_id = mapping_id;
                pending.wheel.add(point, delta, horizontal);
            }
            slot => {
                *slot = Some(PendingHoverWheel {
                    attachment,
                    mapping_id,
                    wheel: PendingWheel::new(point, delta, horizontal),
                });
            }
        }
        self.flush_hover_wheel()
    }

    fn can_flush_focused_stream(&self) -> bool {
        self.core.remote_allowed()
            && self.core.connection == crate::core::Connection::Connected
            && self.core.input.synchronized()
            && self.core.input.focused()
            && self.input_geometry_ready()
            && !self.core.input.arming()
            && (self.core.is_desktop() || self.core.foreground())
            && !self.core.switching.busy()
            && !self.drag.held()
            && !self.core.input.has_pressed_buttons()
            && !self.pointer_route.holds_pointer_focus()
            && self.released_input.is_none()
            && !self.mapped_input.has_pending()
            && self.view.selection_press.is_none()
            && self.caption_menu.is_none()
            && self.core.pending_count() < STREAM_INPUT_PENDING_LIMIT
            && self.core.attached().ok().is_some_and(|att| {
                self.view
                    .video
                    .header()
                    .is_some_and(|h| h.attachment == att)
            })
    }

    fn can_flush_hover_stream(&self, attachment: u64) -> bool {
        self.core.remote_allowed()
            && self.core.connection == crate::core::Connection::Connected
            && self.core.hover_pointer
            && !self.core.switching.busy()
            && !self.core.input_view_changing()
            && !self.core.input.has_pressed_buttons()
            && !self.pointer_route.holds_pointer_focus()
            && self.released_input.is_none()
            && !self.mapped_input.has_pending()
            && self.caption_menu.is_none()
            && self.core.retained.contains_key(&attachment)
            && self.core.pending_count() < STREAM_INPUT_PENDING_LIMIT
    }

    /// Flush any coalesced idle move or wheel immediately before a physical
    /// button press so the remote app sees the final hover/scroll position in
    /// exact chronological order and no pre-click sample can remain stranded
    /// across the press or drag.
    fn flush_pending_before_press(&mut self) -> Result<()> {
        self.pending_hover = None;
        if self.can_flush_focused_stream() {
            let now = Instant::now();
            if let Some(pending) = &self.pending_focused_wheel
                && let Ok(mapping) = self.pointer_context(pending.point, false)
            {
                let point = pending.point;
                for is_horizontal in [false, true] {
                    if self.core.pending_count() >= STREAM_INPUT_PENDING_LIMIT {
                        break;
                    }
                    let Some(delta) = self
                        .pending_focused_wheel
                        .as_ref()
                        .and_then(|p| p.peek_axis(is_horizontal))
                    else {
                        continue;
                    };
                    if let Some(wire) = self.core.send_pointer(
                        vec![0],
                        mapping,
                        Pointer::Wheel {
                            point,
                            delta,
                            horizontal: is_horizontal,
                        },
                        now,
                    )? {
                        if let Some(p) = self.pending_focused_wheel.as_mut() {
                            p.consume_axis(delta, is_horizontal);
                        }
                        self.focused_wheel_lane.record_sent(wire.get(), now);
                    } else {
                        break;
                    }
                }
            }
            if let Some(point) = self.pending_focused_move
                && self.core.pending_count() < STREAM_INPUT_PENDING_LIMIT
                && let Ok(mapping) = self.pointer_context(point, false)
                && let Some(wire) =
                    self.core
                        .send_pointer(vec![0], mapping, Pointer::Move(point), now)?
            {
                self.focused_move_lane.record_sent(wire.get(), now);
            }
        }
        self.pending_focused_move = None;
        self.pending_focused_wheel = None;
        Ok(())
    }

    pub(super) fn stream_input_deadline(&self) -> Option<Instant> {
        let focused_ready = self.can_flush_focused_stream();
        let hover_ready = self
            .pending_hover
            .is_some_and(|(att, _, _)| self.can_flush_hover_stream(att));
        let hover_wheel_ready = self
            .pending_hover_wheel
            .as_ref()
            .is_some_and(|p| self.can_flush_hover_stream(p.attachment));
        [
            self.hover_lane.next_deadline(hover_ready),
            self.hover_wheel_lane.next_deadline(hover_wheel_ready),
            self.focused_move_lane
                .next_deadline(focused_ready && self.pending_focused_move.is_some()),
            self.focused_wheel_lane
                .next_deadline(focused_ready && self.pending_focused_wheel.is_some()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn flush_hover_wheel(&mut self) -> Result<()> {
        if !self.core.remote_allowed()
            || self.core.connection != crate::core::Connection::Connected
            || !self.core.hover_pointer
        {
            self.hover_wheel_lane.clear();
            self.pending_hover_wheel = None;
            return Ok(());
        }
        let Some(attachment) = self.pending_hover_wheel.as_ref().map(|p| p.attachment) else {
            return Ok(());
        };
        if !self.core.retained.contains_key(&attachment) {
            self.pending_hover_wheel = None;
            return Ok(());
        }
        let now = Instant::now();
        if !self.can_flush_hover_stream(attachment) || !self.hover_wheel_lane.can_send(now) {
            return Ok(());
        }
        // Flush both vertical and horizontal touchpad axes in the same 8 ms
        // coalesced turn instead of halving diagonal scroll cadence, consuming
        // each axis only after `send_hover_wheel` actually accepts it.
        for is_horizontal in [false, true] {
            if !self.hover_wheel_lane.has_capacity()
                || self.core.pending_count() >= STREAM_INPUT_PENDING_LIMIT
            {
                break;
            }
            let Some((attachment, mapping_id, point, delta)) =
                self.pending_hover_wheel.as_ref().and_then(|p| {
                    p.wheel
                        .peek_axis(is_horizontal)
                        .map(|delta| (p.attachment, p.mapping_id, p.wheel.point, delta))
                })
            else {
                continue;
            };
            if let Some(wire) = self.core.send_hover_wheel(
                attachment,
                mapping_id,
                point,
                delta,
                is_horizontal,
                now,
            )? {
                if let Some(pending) = self.pending_hover_wheel.as_mut() {
                    pending.wheel.consume_axis(delta, is_horizontal);
                }
                self.hover_wheel_lane.record_sent(wire.get(), now);
            } else {
                break;
            }
        }
        if self
            .pending_hover_wheel
            .as_ref()
            .is_some_and(|p| p.wheel.is_empty())
        {
            self.pending_hover_wheel = None;
        }
        Ok(())
    }

    pub(super) fn flush_focused_wheel(&mut self) -> Result<()> {
        if !self.core.remote_allowed()
            || self.core.connection != crate::core::Connection::Connected
            || !self.core.input.focused()
        {
            self.focused_wheel_lane.clear();
            self.pending_focused_wheel = None;
            return Ok(());
        }
        if !self.core.input.synchronized() {
            self.focused_wheel_lane.clear();
            if !self.core.input.arming() {
                self.pending_focused_wheel = None;
            }
            return Ok(());
        }
        let Some(point) = self.pending_focused_wheel.as_ref().map(|p| p.point) else {
            return Ok(());
        };
        let now = Instant::now();
        if !self.can_flush_focused_stream() || !self.focused_wheel_lane.can_send(now) {
            return Ok(());
        }
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        if !in_view(point, header.size, &header.mapping) {
            self.pending_focused_wheel = None;
            return Ok(());
        }
        let Ok(mapping) = self.pointer_context(point, false) else {
            return Ok(());
        };
        for is_horizontal in [false, true] {
            if !self.focused_wheel_lane.has_capacity()
                || self.core.pending_count() >= STREAM_INPUT_PENDING_LIMIT
            {
                break;
            }
            let Some(delta) = self
                .pending_focused_wheel
                .as_ref()
                .and_then(|p| p.peek_axis(is_horizontal))
            else {
                continue;
            };
            if let Some(wire) = self.core.send_pointer(
                vec![0],
                mapping,
                Pointer::Wheel {
                    point,
                    delta,
                    horizontal: is_horizontal,
                },
                now,
            )? {
                if let Some(pending) = self.pending_focused_wheel.as_mut() {
                    pending.consume_axis(delta, is_horizontal);
                }
                self.focused_wheel_lane.record_sent(wire.get(), now);
            } else {
                break;
            }
        }
        if self
            .pending_focused_wheel
            .as_ref()
            .is_some_and(PendingWheel::is_empty)
        {
            self.pending_focused_wheel = None;
        }
        Ok(())
    }

    pub(super) fn flush_focused_move(&mut self) -> Result<()> {
        if !self.core.remote_allowed()
            || self.core.connection != crate::core::Connection::Connected
            || !self.core.input.focused()
        {
            self.focused_move_lane.clear();
            self.pending_focused_move = None;
            return Ok(());
        }
        if !self.core.input.synchronized() {
            self.focused_move_lane.clear();
            if !self.core.input.arming() {
                self.pending_focused_move = None;
            }
            return Ok(());
        }
        let Some(point) = self.pending_focused_move else {
            return Ok(());
        };
        let now = Instant::now();
        if !self.can_flush_focused_stream() || !self.focused_move_lane.can_send(now) {
            return Ok(());
        }
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        if !in_view(point, header.size, &header.mapping) {
            self.pending_focused_move = None;
            return Ok(());
        }
        let Ok(mapping) = self.pointer_context(point, false) else {
            return Ok(());
        };
        if let Some(wire) = self
            .core
            .send_pointer(vec![0], mapping, Pointer::Move(point), now)?
        {
            let retries = self
                .last_sent_focused_move
                .filter(|&(_, prev, _)| prev == point)
                .map_or(0, |(_, _, r)| r);
            self.pending_focused_move = None;
            self.last_sent_focused_move = Some((wire.get(), point, retries));
            self.focused_move_lane.record_sent(wire.get(), now);
        }
        Ok(())
    }

    pub(super) fn flush_hover(&mut self) -> Result<()> {
        if !self.core.remote_allowed()
            || self.core.connection != crate::core::Connection::Connected
            || !self.core.hover_pointer
        {
            self.hover_lane.clear();
            self.pending_hover = None;
            self.last_sent_hover = None;
            return Ok(());
        }
        let Some((attachment, mapping_id, point)) = self.pending_hover else {
            return Ok(());
        };
        if !self.core.retained.contains_key(&attachment) {
            self.pending_hover = None;
            self.last_sent_hover = None;
            return Ok(());
        }
        let now = Instant::now();
        if !self.can_flush_hover_stream(attachment) || !self.hover_lane.can_send(now) {
            return Ok(());
        }
        // Always refresh `mapping_id` from the latest presented frame of this
        // attachment so a retried or coalesced final hover never submits a stale
        // mapping after a popup or animation frame arrives.
        let live_mapping_id = if self.view.attachment == Some(attachment) {
            self.view
                .video
                .header()
                .map_or(mapping_id, |h| h.mapping_id)
        } else {
            self.views
                .parked_mapping_id(attachment)
                .unwrap_or(mapping_id)
        };
        if let Some(wire) = self
            .core
            .send_hover(attachment, live_mapping_id, point, now)?
        {
            let retries = self
                .last_sent_hover
                .filter(|&(_, prev_att, prev_pt, _)| prev_att == attachment && prev_pt == point)
                .map_or(0, |(_, _, _, r)| r);
            self.pending_hover = None;
            self.last_sent_hover = Some((wire.get(), attachment, point, retries));
            self.hover_lane.record_sent(wire.get(), now);
        }
        Ok(())
    }

    fn try_start_caption_menu(&mut self, sample: viewer::SurfacePoint) -> Result<bool> {
        if self.observer.is_none()
            || !self.view.viewer.has_hidden_caption()
            || self.core.is_desktop()
            || !self.input_geometry_ready()
            || !self.core.remote_allowed()
            || !self.core.input.focused()
            || self.core.switching.busy()
            || !matches!(self.pointer_route, PointerRoute::Direct)
            || self.released_input.is_some()
            || self.mapped_input.has_pending()
            || self.core.input.has_pressed_buttons()
            || sample.buttons != 0x02 // solo MK_RBUTTON
            || sample.modified
        {
            return Ok(false);
        }
        let Some(screen) = sample.screen else {
            return Ok(false);
        };
        let Some(header) = self.view.video.header().cloned() else {
            return Ok(false);
        };
        let Some((window_id, geometry, _)) = header.mapping.window() else {
            return Ok(false);
        };
        let Some(point) = sample
            .in_frame(&header)
            .filter(|p| in_view(*p, header.size, &header.mapping))
        else {
            return Ok(false);
        };
        let dpi = self
            .view
            .viewer
            .local_viewport(header.attachment)
            .map_or(96, |v| v.dpi)
            .max(96);
        let client_top_y = geometry.client[1] - geometry.capture_origin[1];
        let rel_y = point[1] - client_top_y;
        let band = ((60 * u64::from(dpi)) / 96).max(48) as i32;
        if rel_y < 0 || rel_y > band {
            return Ok(false);
        }
        let now = Instant::now();
        let request = self.core.control(
            0,
            Control::WindowHitTest {
                detached_feedback: false,
                presented_landings: false,
                layout_generation: None,
                attachment: header.attachment,
                mapping_id: header.mapping_id,
                window_id,
                point,
            },
            now,
        )?;
        self.caption_menu = Some(CaptionMenuProbe {
            request,
            attachment: header.attachment,
            mapping_id: header.mapping_id,
            point,
            screen,
            deadline: now + std::time::Duration::from_millis(120),
            released: false,
            confirmed: false,
        });
        Ok(true)
    }

    fn flush_caption_menu_to_remote(&mut self, probe: CaptionMenuProbe) -> Result<()> {
        let Some(header) = self
            .view
            .video
            .header()
            .cloned()
            .or_else(|| self.pointer_route.source_header().cloned())
        else {
            return Ok(());
        };
        if header.attachment != probe.attachment {
            return Ok(());
        }
        if self.drag.down(&header, probe.point, Button::Right) {
            self.forward_pointer(
                &header,
                Pointer::Button {
                    point: probe.point,
                    button: Button::Right,
                    down: true,
                },
            )?;
            if probe.released {
                let _ =
                    self.drag
                        .finish(&header, Button::Right, Some(probe.point), Some(probe.point));
                self.forward_pointer(
                    &header,
                    Pointer::Button {
                        point: probe.point,
                        button: Button::Right,
                        down: false,
                    },
                )?;
            }
        }
        Ok(())
    }

    fn handle_caption_menu_event(&mut self, event: &viewer::Event) -> Result<Option<bool>> {
        let Some(mut probe) = self.caption_menu.take() else {
            return Ok(None);
        };
        match event {
            viewer::Event::Move(sample) => {
                if let Some(screen) = sample.screen {
                    let dx = (screen[0] - probe.screen[0]).abs();
                    let dy = (screen[1] - probe.screen[1]).abs();
                    if dx > 8 || dy > 8 {
                        // Right-drag: forward the buffered press and continue normally.
                        self.flush_caption_menu_to_remote(probe)?;
                        return Ok(Some(false));
                    }
                }
                self.caption_menu = Some(probe);
                Ok(Some(true))
            }
            viewer::Event::Button(_, Button::Right, false) => {
                if probe.confirmed {
                    self.view.viewer.open_system_menu(Some(probe.screen));
                } else {
                    probe.released = true;
                    self.caption_menu = Some(probe);
                }
                Ok(Some(true))
            }
            _ => {
                self.flush_caption_menu_to_remote(probe)?;
                Ok(Some(false))
            }
        }
    }

    pub(super) fn expire_caption_menu(&mut self) -> Result<()> {
        if self
            .caption_menu
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.deadline)
            && let Some(probe) = self.caption_menu.take()
        {
            self.flush_caption_menu_to_remote(probe)?;
        }
        Ok(())
    }

    fn ordinary_pointer(&mut self, event: viewer::Event) -> Result<()> {
        let active_source_press = matches!(
            &self.pointer_route,
            PointerRoute::Source(press) if press.release_deadline().is_none()
        );
        if active_source_press
            && self.core.remote_allowed()
            && self.core.input.focused()
            && !self.core.switching.busy()
        {
            if let Some(live) = self.view.video.header().cloned()
                && let Some(drag) = self.pointer_route.source()
            {
                drag.refresh_header(&live);
            }
            match event {
                viewer::Event::Move(local) if local.press != 0 && local.screen.is_some() => {
                    if let Some(target) = local.landing.filter(|l| {
                        Some(l.attachment) != self.view.attachment
                            && Some(l.attachment) != self.view.gesture_carrier
                    }) {
                        self.views.last_drag_landing = Some(target.attachment);
                    }
                    let point = self.view.video.header().and_then(|header| {
                        let visible = local
                            .in_frame(header)
                            .filter(|p| in_view(*p, header.size, &header.mapping));
                        let signed = local.signed_in_frame(header);
                        if self.drag.held() {
                            signed.and_then(|p| self.drag.motion(header, p))
                        } else {
                            visible
                        }
                    });
                    return self.physical_input(PhysicalInput::Motion {
                        point,
                        screen: local.screen.expect("screen checked"),
                        landing: local.landing,
                        press: local.press,
                    });
                }
                viewer::Event::Button(local, Button::Left, false) if local.press != 0 => {
                    if let Some(target) = local.landing.filter(|l| {
                        Some(l.attachment) != self.view.attachment
                            && Some(l.attachment) != self.view.gesture_carrier
                    }) {
                        self.views.last_drag_landing = Some(target.attachment);
                    }
                    let (legacy_move, legacy_point) = if let Some(header) = self.view.video.header()
                    {
                        let visible = local
                            .in_frame(header)
                            .filter(|p| in_view(*p, header.size, &header.mapping));
                        let signed = local.signed_in_frame(header);
                        let (motion, endpoint) =
                            self.drag.finish(header, Button::Left, visible, signed);
                        let fallback = endpoint
                            .or_else(|| {
                                local
                                    .screen
                                    .and_then(|s| self.pointer_route.source_ref()?.point_at(s))
                            })
                            .unwrap_or_else(|| {
                                self.pointer_route
                                    .source_ref()
                                    .expect("active source press")
                                    .source_point()
                                    .point
                            });
                        (motion, fallback)
                    } else {
                        self.drag = Default::default();
                        let fallback = local
                            .screen
                            .and_then(|s| self.pointer_route.source_ref()?.point_at(s))
                            .unwrap_or_else(|| {
                                self.pointer_route
                                    .source_ref()
                                    .expect("active source press")
                                    .source_point()
                                    .point
                            });
                        (None, fallback)
                    };
                    return self.physical_input(PhysicalInput::PrimaryUp {
                        legacy_point,
                        legacy_move,
                        screen: local.screen,
                        landing: local.landing,
                        press: local.press,
                    });
                }
                _ => {}
            }
        }
        if self.view.gesture_carrier.is_some() {
            // A retired capture carrier owns no live video surface; only the
            // active retained left-drag moves/UP above may route through it.
            return Ok(());
        }
        let idle_move_or_wheel = match &event {
            viewer::Event::Move(s) | viewer::Event::Wheel(s, ..) => {
                s.buttons == 0 && s.contact == 0
            }
            _ => false,
        };
        let needs_hover_fallback = idle_move_or_wheel
            && ((!self.core.is_desktop() && !self.core.foreground())
                || (!self.core.input.synchronized() && !self.core.input.arming()));
        if !self.input_geometry_ready()
            || !self.core.remote_allowed()
            || !self.core.input.focused()
            || self.core.switching.busy()
            || needs_hover_fallback
        {
            if let viewer::Event::Move(sample) = event
                && let (Some(attachment), Some(header)) =
                    (self.view.attachment, self.view.video.header().cloned())
            {
                return self.queue_unfocused_hover(attachment, &header, sample);
            }
            if let viewer::Event::Wheel(sample, delta, horizontal) = event
                && let (Some(attachment), Some(header)) =
                    (self.view.attachment, self.view.video.header().cloned())
            {
                return self.send_unfocused_wheel(attachment, &header, sample, delta, horizontal);
            }
            if let viewer::Event::Button(_, button, false) = event
                && self.core.input.owns_button(button)
            {
                self.abandon_pointer_gesture()?;
            }
            return Ok(());
        }
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        let local = match event {
            viewer::Event::Move(p) | viewer::Event::Button(p, ..) | viewer::Event::Wheel(p, ..) => {
                p
            }
            _ => unreachable!(),
        };
        let visible = local
            .in_frame(header)
            .filter(|p| in_view(*p, header.size, &header.mapping));
        let signed = local.signed_in_frame(header);
        let mut final_move = None;
        let pointer = match event {
            viewer::Event::Move(_) => {
                let point = if self.drag.held() {
                    signed.and_then(|p| self.drag.motion(header, p))
                } else {
                    visible
                };
                if local.press != 0
                    && let Some(screen) = local.screen
                {
                    return self.physical_input(PhysicalInput::Motion {
                        point,
                        screen,
                        landing: local.landing,
                        press: local.press,
                    });
                }
                let Some(point) = point else { return Ok(()) };
                Pointer::Move(point)
            }
            viewer::Event::Button(_, button, true) => {
                let Some(point) = visible.filter(|p| self.drag.down(header, *p, button)) else {
                    return Ok(());
                };
                if button == Button::Left
                    && local.press != 0
                    && let Some(origin) = local.origin
                {
                    return self.physical_input(PhysicalInput::PrimaryDown {
                        press: local.press,
                        origin,
                        modified: local.modified,
                        down_at: local.down_at.unwrap_or_else(Instant::now),
                    });
                }
                Pointer::Button {
                    point,
                    button,
                    down: true,
                }
            }
            viewer::Event::Button(_, button, false) => {
                let held = self.drag.owns(button) || self.core.input.owns_button(button);
                let (motion, endpoint) = self.drag.finish(header, button, visible, signed);
                final_move = motion;
                let Some(point) = endpoint else {
                    if held {
                        self.abandon_pointer_gesture()?;
                    }
                    return Ok(());
                };
                Pointer::Button {
                    point,
                    button,
                    down: false,
                }
            }
            viewer::Event::Wheel(sample, delta, horizontal) => {
                let Some(point) = visible else {
                    // When Windows or a touchpad driver delivers WM_MOUSEWHEEL to
                    // the focused viewer even though the pointer rests over another
                    // mapped remote window, forward it to that hovered window.
                    if delta != 0
                        && self.core.hover_pointer
                        && self.core.remote_allowed()
                        && !self.core.switching.busy()
                        && !self.core.input.has_pressed_buttons()
                        && !self.pointer_route.holds_pointer_focus()
                        && self.released_input.is_none()
                        && !self.mapped_input.has_pending()
                        && sample.buttons == 0
                        && sample.contact == 0
                        && let Some(landing) = sample.landing
                        && Some(landing.attachment) != self.view.attachment
                        && let Some(target_header) = self
                            .views
                            .parked
                            .get(&landing.attachment)
                            .and_then(|slot| slot.video.header())
                        && target_header.attachment == landing.attachment
                        && target_header.mapping_id == landing.mapping_id
                        && in_view(landing.point, target_header.size, &target_header.mapping)
                    {
                        return self.queue_hover_wheel_point(
                            landing.attachment,
                            landing.mapping_id,
                            landing.point,
                            delta,
                            horizontal,
                        );
                    }
                    return Ok(());
                };
                Pointer::Wheel {
                    point,
                    delta,
                    horizontal,
                }
            }
            _ => unreachable!(),
        };
        if let Pointer::Button {
            button: Button::Left,
            down: false,
            point,
        } = pointer
            && local.press != 0
        {
            return self.physical_input(PhysicalInput::PrimaryUp {
                legacy_point: point,
                legacy_move: final_move,
                screen: local.screen,
                landing: local.landing,
                press: local.press,
            });
        }
        if let Some(p) = final_move {
            self.physical_input(PhysicalInput::Pointer(
                Pointer::Move(p),
                local.press,
                local.landing,
            ))?;
        }
        self.physical_input(PhysicalInput::Pointer(pointer, local.press, local.landing))
    }

    pub(super) fn follow_source_drag(&mut self) {
        if let PointerRoute::Source(press) = &self.pointer_route
            && (!self.core.remote_allowed()
                || self.core.switching.busy()
                || !self.core.input.focused()
                || !self.core.input.synchronized()
                || self.core.input.epoch() != press.epoch()
                || self.core.input.arming())
        {
            self.end_pointer_route();
            return;
        }
        if self.view.gesture_carrier.is_none()
            && let Some(drag) = self.pointer_route.source_ref()
        {
            let moving_passthrough = drag.moving_window() && !drag.projects_caption();
            self.view.viewer.set_drag_passthrough(moving_passthrough);
        }
        if let (Some(drag), Some(header)) =
            (self.pointer_route.projection(), self.view.video.header())
        {
            drag.refresh_header(header);
            if drag.awaits_foreground_frame(header, self.core.foreground()) {
                return;
            }
            let mut restored_now = false;
            if self.core.foreground() && drag.has_pending_remote_restore() {
                if self.view.viewer.apply_remote_source_restore(
                    drag,
                    header,
                    self.core.workspace_displays,
                    self.core.workspace_origin,
                ) {
                    self.view.modes.accept_remote_normal();
                    self.view.layout = None;
                    restored_now = true;
                } else {
                    self.stop_pointer_projection();
                    return;
                }
            }
            if self.view.gesture_carrier.is_none() {
                let moving_passthrough = drag.moving_window() && !drag.projects_caption();
                self.view.viewer.set_drag_passthrough(moving_passthrough);
            }
            if self.core.foreground()
                && (drag.awaiting_caption_projection()
                    || (!restored_now && self.view.viewer.should_handoff_snap_edge(drag)))
            {
                let awaiting_projection = drag.awaiting_caption_projection();
                let was_maximized = drag.was_maximized();
                if self.view.viewer.handoff_caption_move(drag, header) {
                    self.end_pointer_route();
                    if was_maximized {
                        self.view.modes.accept_remote_normal();
                        self.view.layout = None;
                    }
                    let _ = self.core.release(Instant::now());
                    return;
                }
                if awaiting_projection {
                    self.view.viewer.begin_caption_projection(drag, header);
                }
            }
            if !self.core.foreground() || !self.view.viewer.follow_drag(drag, header) {
                self.stop_pointer_projection();
            }
        }
    }

    fn stop_pointer_projection(&mut self) {
        if self.pointer_route.stop_projection() {
            self.view.viewer.finish_caption_projection();
        }
    }

    fn flush_drag_motion(&mut self, terminal: bool) -> Result<()> {
        let Some(drag) = self.pointer_route.source() else {
            return Ok(());
        };
        let mapping_id = self
            .view
            .video
            .header()
            .filter(|h| h.attachment == drag.source_point().attachment)
            .map_or(drag.header().mapping_id, |h| h.mapping_id);
        while let Some((hit, sample)) = drag.next(terminal) {
            let command = InputCommand::PointerMove {
                epoch: drag.epoch(),
                mapping_id,
                point: sample.point,
            };
            let id = self.core.send_bound_input(
                vec![0],
                command,
                Some(hit),
                sample.landing,
                Instant::now(),
            )?;
            drag.sent(id);
        }
        Ok(())
    }

    pub(super) fn physical_input(&mut self, input: PhysicalInput) -> Result<()> {
        if matches!(&self.pointer_route, PointerRoute::Source(press) if press.preserves_drag_modifiers())
            && self.core.input.owns_button(Button::Left)
            && self.should_wait_for_keys()
        {
            return self.queue_after_keys(input);
        }
        self.deliver_physical_input(input)
    }

    fn deliver_physical_input(&mut self, input: PhysicalInput) -> Result<()> {
        if let Some(release) = &mut self.released_input {
            if self.view.gesture_carrier.is_some() {
                // Once physical UP is queued on a retired capture carrier, do
                // not abandon the in-flight UP on trailing key/mouse noise.
                return Ok(());
            }
            if self
                .view
                .video
                .header()
                .is_none_or(|h| !release.push(input, h))
            {
                self.abandon_pointer_gesture()?;
            }
            return Ok(());
        }
        if let PointerRoute::Hit { test, .. }
        | PointerRoute::Activating { test, .. }
        | PointerRoute::Native(test) = &mut self.pointer_route
        {
            if !test.push(input) {
                self.abandon_pointer_gesture()?;
            }
            return Ok(());
        }
        let modified_down = matches!(input, PhysicalInput::PrimaryDown { modified: true, .. });
        let down_at = match input {
            PhysicalInput::PrimaryDown { down_at, .. } => Some(down_at),
            _ => None,
        };
        let (pointer, press, origin, landing) = match input {
            PhysicalInput::PrimaryDown { press, origin, .. } => (
                Pointer::Button {
                    button: Button::Left,
                    point: origin.image,
                    down: true,
                },
                press,
                Some(origin),
                None,
            ),
            PhysicalInput::PrimaryUp {
                press,
                screen,
                legacy_point,
                legacy_move,
                landing,
            } => {
                let point = if let Some(drag) = self.pointer_route.source() {
                    let Some(point) = screen.and_then(|screen| {
                        drag.finish_motion(press, screen, landing, legacy_point)
                    }) else {
                        return self.abandon_pointer_gesture();
                    };
                    point
                } else {
                    if let Some(point) = legacy_move
                        && let Some(header) = self.view.video.header().cloned()
                    {
                        self.forward_pointer(&header, Pointer::Move(point))?;
                    }
                    legacy_point
                };
                (
                    Pointer::Button {
                        button: Button::Left,
                        down: false,
                        point,
                    },
                    press,
                    None,
                    landing,
                )
            }
            PhysicalInput::Key(raw) => {
                if self.core.is_desktop()
                    && raw.down
                    && self.core.input.focused()
                    && !self.core.input.synchronized()
                    && !self.core.input.arming()
                    && self.core.remote_allowed()
                    && !self.core.switching.busy()
                    && self.input_geometry_ready()
                {
                    let _ = self.activate(0);
                }
                if self.core.input.arming()
                    && self.core.remote_allowed()
                    && self.view.viewer.has_input_focus()
                    && let Some(header) = self.view.video.header()
                {
                    match self.core.input.queue_key_after_click(header, raw) {
                        Ok(true) => return Ok(()),
                        Ok(false) => {}
                        Err(error) => {
                            self.core.release(Instant::now())?;
                            return Err(error);
                        }
                    }
                }
                let preserves = matches!(&self.pointer_route, PointerRoute::Source(press) if press.preserves_drag_modifiers())
                    && self.core.input.owns_button(Button::Left)
                    && crate::hit_test::drop_modifier(raw);
                if preserves {
                    self.flush_drag_motion(true)?;
                }
                let forwarded = self.key(
                    0,
                    raw,
                    self.core.input.focused()
                        && !self.core.input.arming()
                        && (self.core.foreground()
                            || (preserves && self.core.retained_gesture().is_some())),
                )?;
                // A registered local hotkey can consume DOWN while Windows
                // still delivers its unmatched UP to the focused surface.
                if forwarded && !preserves && raw.down {
                    self.end_pointer_route();
                }
                return Ok(());
            }
            PhysicalInput::Motion {
                screen,
                point,
                landing,
                press,
            } => {
                if self.core.input.owns_button(Button::Left)
                    && let Some(drag) = self.pointer_route.source()
                    && drag.move_at(press, screen, landing)
                {
                    return self.flush_drag_motion(false);
                }
                let Some(point) = point else { return Ok(()) };
                (Pointer::Move(point), press, None, landing)
            }
            PhysicalInput::Pointer(pointer, press, landing) => (pointer, press, None, landing),
        };
        let Some(header) = self
            .view
            .video
            .header()
            .cloned()
            .or_else(|| self.pointer_route.source_header().cloned())
        else {
            return Ok(());
        };
        let release = matches!(
            pointer,
            Pointer::Button {
                button: Button::Left,
                down: false,
                ..
            }
        );
        if release && matches!(self.pointer_route, PointerRoute::Source(_)) {
            self.flush_drag_motion(true)?;
        } else if !matches!(pointer, Pointer::Move(_)) {
            self.end_pointer_route();
        }
        if self.observer.is_some()
            && !self.view.viewer.is_transient_popup()
            && !self.view.viewer.is_no_activate_overlay()
            && press != 0
            && let Pointer::Button {
                point,
                button: Button::Left,
                down: true,
            } = pointer
            && let Some((root, _, surfaces)) = header.mapping.window()
            && hit_surface(point, header.size, surfaces)
                .is_some_and(|s| s.window_id == root && s.enabled)
        {
            let now = Instant::now();
            if self.core.input.synchronized()
                && !self.core.input.arming()
                && self.core.foreground()
                && self
                    .recent_client_hit
                    .is_some_and(|hit| hit.matches(&header, root, point, now))
            {
                self.recent_client_hit = None;
                return self.forward_pointer(&header, pointer);
            }
            let request = self.query_hit(&header, root, point)?;
            let source = anyremote_session::RequestId::new(request).and_then(|hit| {
                self.view
                    .viewer
                    .observe_drag(hit, press, self.core.input.epoch(), origin?, &header)
            });
            let mut test = HitTest::new(request, root, point, press, &header, now);
            test.screen = origin.map(|o| o.screen);
            test.pressed_at = down_at.unwrap_or(now);
            test.chord = modified_down;
            self.pointer_route = PointerRoute::Hit {
                test,
                source: source.map(Box::new),
            };
            return Ok(());
        }
        if release
            && matches!(self.pointer_route, PointerRoute::Source(_))
            && self.core.input.synchronized()
            && !self.core.input.arming()
        {
            let now = Instant::now();
            let carrier = self.view.gesture_carrier.is_some();
            if let Some(drag) = self.pointer_route.source() {
                self.released_input = Some(crate::hit_test::ReleaseOrder::from_gesture(
                    drag.release_order(pointer, landing, &header),
                    now,
                ));
                if !carrier && drag.release(press, now) {
                    self.follow_source_drag();
                } else {
                    self.end_pointer_route();
                }
            } else {
                self.end_pointer_route();
            }
            return self.drain_after_release();
        }
        self.forward_pointer(&header, pointer)
    }

    fn end_pointer_route(&mut self) {
        self.view.viewer.end_feedback();
        self.stop_pointer_projection();
        if self.view.gesture_carrier.is_none() {
            self.view.viewer.set_drag_passthrough(false);
        }
        self.pointer_route = PointerRoute::Direct;
    }

    pub(super) fn cancel_pointer_gesture(&mut self) {
        self.caption_snap = None;
        self.released_input = None;
        self.recent_client_hit = None;
        self.pending_hover = None;
        self.last_sent_hover = None;
        self.pending_focused_move = None;
        self.last_sent_focused_move = None;
        self.focused_move_lane.clear();
        self.pending_focused_wheel = None;
        self.focused_wheel_lane.clear();
        self.pending_hover_wheel = None;
        self.hover_wheel_lane.clear();
        self.mapped_input.clear();
        self.end_pointer_route();
        self.view.selection_press = None;
        self.drag = Default::default();
        self.view.viewer.cancel_frame_gesture();
    }

    fn query_hit(&mut self, frame: &VideoHeader, window: u64, point: [i32; 2]) -> Result<u64> {
        self.core.control(
            0,
            Control::WindowHitTest {
                detached_feedback: true,
                presented_landings: true,
                layout_generation: self.views.layout.confirmed_generation(frame.attachment),
                attachment: frame.attachment,
                mapping_id: frame.mapping_id,
                window_id: window,
                point,
            },
            Instant::now(),
        )
    }

    fn hit_frame(&self, test: &HitTest) -> Option<VideoHeader> {
        let header = self.eligible_hit_frame(test)?;
        test.current(header, Instant::now()).then(|| header.clone())
    }

    fn eligible_hit_frame(&self, test: &HitTest) -> Option<&VideoHeader> {
        let header = self.view.video.header()?;
        if !self.input_geometry_ready()
            || !self.core.remote_allowed()
            || !self.core.input.focused()
            || !self.view.viewer.has_input_focus()
            || self.core.switching.busy()
            || Instant::now() >= test.deadline
            || !self
                .core
                .attachment
                .as_ref()
                .is_some_and(|a| a.id == header.attachment)
        {
            return None;
        }
        let (_, geometry, _) = header.mapping.window()?;
        self.core
            .windows
            .iter()
            .any(|w| {
                w.window_id == test.window
                    && w.visible
                    && w.enabled
                    && !w.minimized
                    && w.geometry.layout_revision == geometry.layout_revision
                    && w.geometry.window == geometry.window
                    && w.geometry.client == geometry.client
            })
            .then_some(header)
    }

    pub(super) fn hit_reply(&mut self, event: &ServerEvent) -> Result<()> {
        if self
            .caption_menu
            .as_ref()
            .is_some_and(|p| event.request_id().is_some_and(|id| id.get() == p.request))
        {
            let probe = self.caption_menu.take().unwrap();
            let is_caption = matches!(
                event,
                ServerEvent::WindowHitTest {
                    attachment,
                    mapping_id,
                    hit,
                    caption_menu,
                    ..
                } if *attachment == probe.attachment
                    && *mapping_id == probe.mapping_id
                    && (*hit == anyremote_session::WindowHit::Caption || *caption_menu)
            );
            if is_caption {
                if probe.released {
                    self.view.viewer.open_system_menu(Some(probe.screen));
                } else {
                    self.caption_menu = Some(CaptionMenuProbe {
                        confirmed: true,
                        ..probe
                    });
                }
            } else {
                self.flush_caption_menu_to_remote(probe)?;
            }
            return Ok(());
        }
        if !matches!(&self.pointer_route, PointerRoute::Hit { test, .. }
            if event.request_id().is_some_and(|id| id.get() == test.request))
        {
            return Ok(());
        }
        let PointerRoute::Hit { mut test, source } = std::mem::take(&mut self.pointer_route) else {
            unreachable!("matched pending hit test")
        };
        if source
            .as_ref()
            .is_some_and(|s| s.epoch() == self.core.input.epoch())
            && test.await_frame(event, self.view.video.header(), Instant::now())
        {
            self.pointer_route = PointerRoute::Hit { test, source };
            return Ok(());
        }
        let Some((header, hit)) = self.hit_frame(&test).zip(test.result(event)) else {
            self.abandon_pointer_gesture()?;
            if let ServerEvent::Error { error, .. } = event {
                self.error(0, "window_hit", &error.message)?;
            }
            return Ok(());
        };
        let active =
            self.core.input.synchronized() && !self.core.input.arming() && self.core.foreground();
        if hit == anyremote_session::WindowHit::Client {
            self.view.viewer.clear_native_frame_click();
            let dpi = self
                .view
                .viewer
                .local_viewport(header.attachment)
                .map_or(96, |v| v.dpi)
                .max(96);
            self.recent_client_hit = crate::hit_test::RecentClientHit::from_hit(
                &header,
                test.window,
                test.point,
                dpi,
                self.view.viewer.has_hidden_caption(),
                Instant::now(),
            );
        } else {
            self.recent_client_hit = None;
        }
        if let ServerEvent::WindowHitTest {
            supports_root_drag: true,
            supports_ordered_release,
            supports_source_landing,
            presented_landings,
            layout_generation,
            preserves_drag_modifiers,
            hit: anyremote_session::WindowHit::Client,
            mapping_id,
            ..
        } = event
            && (!test.chord || (*preserves_drag_modifiers && test.only_drag_modifiers))
            && (active
                || (source_landing_enabled(*supports_ordered_release, *supports_source_landing)
                    && (!test.chord || (*preserves_drag_modifiers && test.only_drag_modifiers))
                    && (*presented_landings
                        || layout_generation.is_some_and(|g| {
                            self.views.layout.confirmed_generation(header.attachment) == Some(g)
                        }))))
            && self.input_geometry_ready()
            && let Some(request) = anyremote_session::RequestId::new(test.request)
            && let Some(mut tracking) =
                source.filter(|drag| drag.epoch() == self.core.input.epoch())
        {
            let now = Instant::now();
            let members =
                if source_landing_enabled(*supports_ordered_release, *supports_source_landing) {
                    match layout_generation.filter(|_| !*presented_landings) {
                        None => Some(Vec::new()),
                        Some(generation) => {
                            self.views.layout.members(header.attachment, generation)
                        }
                    }
                } else {
                    Some(Vec::new())
                };
            let Some(members) = members else {
                // The hit reply named a layout generation which no longer
                // describes the presented members. No native DOWN exists yet,
                // so discard the local press without manufacturing a release.
                self.abandon_pointer_gesture()?;
                return Ok(());
            };
            ensure!(
                tracking.hit() == Some(request) && tracking.down().is_none(),
                "source press owner does not match the pending hit"
            );
            let down = if active {
                self.core
                    .send_bound_pointer(
                        vec![0],
                        *mapping_id,
                        Pointer::Button {
                            point: test.point,
                            button: Button::Left,
                            down: true,
                        },
                        Some(request),
                        None,
                        now,
                    )?
                    .context("unable to begin observed source press")?
            } else {
                let down = self.core.activate_source_press(
                    test.pressed_frame(),
                    test.point,
                    request,
                    now,
                )?;
                tracking.set_epoch(self.core.input.epoch());
                down
            };
            if !tracking.promote(
                down,
                *supports_ordered_release,
                *presented_landings,
                members,
                *preserves_drag_modifiers,
            ) {
                // The native DOWN request exists, so cleanup must run even
                // though this state is unreachable without a programming error.
                self.abandon_pointer_gesture()?;
                return self.error(
                    0,
                    "pointer_gesture",
                    "source press owner was already promoted",
                );
            }
            if let Some(binding) = tracking.binding() {
                self.view
                    .viewer
                    .arm_feedback(binding, tracking.feedback_origin());
            }
            if !active {
                self.pointer_route = PointerRoute::Activating {
                    test,
                    press: tracking,
                };
                return Ok(());
            }
            return self.continue_source_press(test, tracking);
        }
        let allow_caption_modifiers =
            hit == anyremote_session::WindowHit::Caption && test.only_drag_modifiers;
        if (test.chord && !allow_caption_modifiers) || !self.view.viewer.handles_hit(hit) {
            self.view.viewer.clear_native_frame_click();
            return self.finish_hit(test, &header, true);
        }
        if !test.chord
            && let Some(screen) = test.screen
            && self.view.viewer.consume_native_frame_double_click(
                header.attachment,
                hit,
                screen,
                test.pressed_at,
            )
        {
            self.view.viewer.frame_double_click(
                test.press,
                header.attachment,
                hit,
                screen,
                test.deadline,
            )?;
            self.pointer_route = PointerRoute::Native(test);
            return Ok(());
        }
        if test.released {
            if !test.chord
                && let Some(screen) = test.screen
            {
                self.view.viewer.record_native_frame_click(
                    header.attachment,
                    hit,
                    screen,
                    test.pressed_at,
                );
            } else {
                self.view.viewer.clear_native_frame_click();
            }
            return self.finish_hit(test, &header, false);
        }
        // A queued mouse/key message can turn this solo press into a chord
        // before User32 takes capture. Hold its input until WndProc rechecks.
        self.view.viewer.frame_gesture_with_click(
            test.press,
            header.attachment,
            hit,
            (!test.chord)
                .then(|| test.screen.map(|screen| (screen, test.pressed_at)))
                .flatten(),
            test.deadline,
        )?;
        self.pointer_route = PointerRoute::Native(test);
        Ok(())
    }

    fn finish_hit(&mut self, mut test: HitTest, header: &VideoHeader, remote: bool) -> Result<()> {
        if remote {
            self.forward_pointer(
                header,
                Pointer::Button {
                    point: test.point,
                    button: Button::Left,
                    down: true,
                },
            )?;
        } else {
            test.consume_local_press();
            self.abandon_pointer_gesture()?;
        }
        for input in test.following {
            self.physical_input(input)?;
        }
        Ok(())
    }

    fn continue_source_press(
        &mut self,
        test: HitTest,
        press: Box<viewer::SourceDrag>,
    ) -> Result<()> {
        self.views.last_drag_landing = None;
        self.views.carrier_origin_app_id = self
            .core
            .windows
            .iter()
            .find(|w| w.window_id == test.window)
            .map(|w| w.app_id);
        self.pointer_route = PointerRoute::Source(press);
        for input in test.following {
            self.physical_input(input)?;
        }
        Ok(())
    }

    pub(super) fn finish_source_activation(&mut self) -> Result<()> {
        let PointerRoute::Activating { test, press } = &self.pointer_route else {
            return Ok(());
        };
        if self.hit_frame(test).is_none()
            || press.epoch() != self.core.input.epoch()
            || !self.core.input.owns_button(Button::Left)
        {
            return self.abandon_pointer_gesture();
        }
        if self.core.input.arming() || !self.core.input.synchronized() || !self.core.foreground() {
            return Ok(());
        }
        let PointerRoute::Activating { test, press } = std::mem::take(&mut self.pointer_route)
        else {
            unreachable!()
        };
        self.continue_source_press(test, press)
    }

    pub(super) fn native_frame_result(
        &mut self,
        press: u64,
        outcome: crate::hit_test::GestureOutcome,
    ) -> Result<()> {
        if !matches!(&self.pointer_route, PointerRoute::Native(test) if test.press == press) {
            return Ok(());
        }
        let PointerRoute::Native(test) = std::mem::take(&mut self.pointer_route) else {
            unreachable!("matched native gesture")
        };
        if let Some(remote) = outcome.remote(test.chord)
            && let Some(header) = self.hit_frame(&test)
        {
            self.finish_hit(test, &header, remote)
        } else {
            self.abandon_pointer_gesture()
        }
    }

    pub(super) fn forward_pointer(&mut self, header: &VideoHeader, pointer: Pointer) -> Result<()> {
        let release = matches!(pointer, Pointer::Button { down: false, .. });
        if !release
            && !self.core.input.arming()
            && self.core.input.synchronized()
            && !self.core.foreground()
        {
            if matches!(pointer, Pointer::Button { down: true, .. }) {
                self.activate(0)?;
            } else {
                return Ok(());
            }
        }
        if !self.core.input.synchronized() || self.core.input.arming() {
            if matches!(pointer, Pointer::Button { down: true, .. }) && !self.core.input.arming() {
                self.activate(0)?;
            }
            if self.core.input.arming() {
                if matches!(pointer, Pointer::Button { down: true, .. }) {
                    // A button press during arming supersedes any earlier idle
                    // move/wheel/hover buffered before the click.
                    self.pending_hover = None;
                    self.pending_focused_move = None;
                    self.pending_focused_wheel = None;
                } else if !self.drag.held()
                    && !self.core.input.has_pressed_buttons()
                    && !self.core.input.click_in_progress()
                    && !self.pointer_route.holds_pointer_focus()
                    && self.released_input.is_none()
                    && !self.mapped_input.has_pending()
                {
                    // Only buffer idle motion/wheel when no activation click is
                    // in progress; once a click is queued in `core.input`,
                    // `queue_pointer` owns subsequent moves in FIFO order.
                    match pointer {
                        Pointer::Move(point) => {
                            self.pending_hover = None;
                            self.pending_focused_move = Some(point);
                        }
                        Pointer::Wheel {
                            point,
                            delta,
                            horizontal,
                        } if delta != 0 => {
                            self.pending_hover = None;
                            self.pending_focused_move = None;
                            match &mut self.pending_focused_wheel {
                                Some(pending) => pending.add(point, delta, horizontal),
                                slot => *slot = Some(PendingWheel::new(point, delta, horizontal)),
                            }
                        }
                        _ => {}
                    }
                }
                if let Err(error) = self.core.input.queue_pointer(header, pointer) {
                    self.core.release(Instant::now())?;
                    return Err(error);
                }
            }
            return Ok(());
        }
        if let Pointer::Move(point) = pointer
            && !self.drag.held()
            && !self.core.input.has_pressed_buttons()
            && !self.pointer_route.holds_pointer_focus()
            && self.released_input.is_none()
            && !self.mapped_input.has_pending()
        {
            self.pending_hover = None;
            self.last_sent_hover = None;
            self.last_sent_focused_move = None;
            self.pending_focused_move = Some(point);
            return self.flush_focused_move();
        }
        if let Pointer::Wheel {
            point,
            delta,
            horizontal,
        } = pointer
            && !self.drag.held()
            && !self.core.input.has_pressed_buttons()
            && !self.pointer_route.holds_pointer_focus()
            && self.released_input.is_none()
            && !self.mapped_input.has_pending()
        {
            if delta == 0 {
                return Ok(());
            }
            self.pending_hover = None;
            self.pending_focused_move = None;
            match &mut self.pending_focused_wheel {
                Some(pending) => pending.add(point, delta, horizontal),
                slot => *slot = Some(PendingWheel::new(point, delta, horizontal)),
            }
            return self.flush_focused_wheel();
        }
        // Any button press or held-button transition supersedes deferred idle
        // motion/wheel; a delayed release (`down: false`) must not wipe a
        // post-UP trailing move buffered while the release was settling.
        if !release {
            self.pending_hover = None;
            self.pending_focused_move = None;
            self.pending_focused_wheel = None;
        }
        self.pointer(0, pointer)
    }
    pub(super) fn observe_pointer(&mut self, event: &ServerEvent) -> Result<()> {
        if let ServerEvent::InputResult {
            request_id,
            outcome,
            ..
        } = event
        {
            let wire = request_id.get();
            if let Some((sent_wire, point, retries)) = self.last_sent_focused_move
                && sent_wire == wire
            {
                if matches!(outcome, anyremote_session::InputOutcome::Accepted) {
                    self.last_sent_focused_move = None;
                } else if self.pending_focused_move.is_none()
                    && retries < 2
                    && self.can_flush_focused_stream()
                {
                    // Re-queue the final resting cursor position once a stale
                    // mapping rejection arrives so Chrome tab hover cards never
                    // freeze on a previous tab after the mouse stops moving.
                    self.last_sent_focused_move = Some((0, point, retries + 1));
                    self.pending_focused_move = Some(point);
                } else {
                    self.last_sent_focused_move = None;
                }
            }
            if let Some((sent_wire, attachment, point, retries)) = self.last_sent_hover
                && sent_wire == wire
            {
                if matches!(outcome, anyremote_session::InputOutcome::Accepted) {
                    self.last_sent_hover = None;
                } else if self.pending_hover.is_none()
                    && retries < 2
                    && self.can_flush_hover_stream(attachment)
                {
                    let live_mapping_id = if self.view.attachment == Some(attachment) {
                        self.view.video.header().map(|h| h.mapping_id)
                    } else {
                        self.views.parked_mapping_id(attachment)
                    };
                    if let Some(mapping_id) = live_mapping_id {
                        self.last_sent_hover = Some((0, attachment, point, retries + 1));
                        self.pending_hover = Some((attachment, mapping_id, point));
                    } else {
                        self.last_sent_hover = None;
                    }
                } else {
                    self.last_sent_hover = None;
                }
            }
        }
        if let ServerEvent::InputResult {
            request_id,
            attachment,
            outcome,
            cleanup,
            state,
            ..
        } = event
            && self.caption_snap.as_ref().is_some_and(|s| {
                s.stage == SnapStage::Sent(*request_id) && s.attachment == *attachment
            })
            && let Some(mut snap) = self.caption_snap.take()
            && self.view.attachment == Some(*attachment)
            && self.core.remote_allowed()
            && matches!(outcome, anyremote_session::InputOutcome::Accepted)
            && cleanup.is_none()
            && state
                .as_ref()
                .is_some_and(|s| s.keyboard.synchronized && s.buttons.is_empty())
            && self
                .view
                .viewer
                .place_caption_snap(snap.press, snap.monitor)
        {
            snap.stage = SnapStage::AwaitPlacement;
            self.caption_snap = Some(snap);
        }
        self.observe_drop_release(event)?;
        if self
            .released_input
            .as_mut()
            .is_some_and(|r| !r.observe(event))
        {
            self.abandon_pointer_gesture()?;
        }
        if let Some(projection) = self.pointer_route.caption_offer(event)
            && self.core.remote_allowed()
            && self.core.input.focused()
            && self.core.input.epoch() == projection.epoch()
            && !self.core.switching.busy()
            && let Some(header) = self.view.video.header()
        {
            let was_maximized = projection.was_maximized();
            if self.view.viewer.handoff_caption_move(projection, header) {
                self.end_pointer_route();
                if was_maximized {
                    self.view.modes.accept_remote_normal();
                    self.view.layout = None;
                }
                self.core.release(Instant::now())?;
                return Ok(());
            }
            self.view
                .viewer
                .begin_caption_projection(projection, header);
        }
        let ack = self
            .pointer_route
            .source()
            .and_then(|drag| drag.acknowledged(event));
        if ack == Some(false) {
            self.end_pointer_route();
        } else if self.pointer_route.source().is_some()
            || matches!(
                event,
                ServerEvent::Mapping { .. }
                    | ServerEvent::WindowChanged {
                        root_translation: Some(_),
                        ..
                    }
            )
        {
            self.follow_source_drag();
        }
        if ack == Some(true) {
            self.flush_drag_motion(false)?;
        }
        Ok(())
    }

    pub(super) fn check_pointer_route(&mut self) -> Result<()> {
        self.drain_mapped_input()?;
        self.drain_after_release()?;
        if matches!(&self.pointer_route, PointerRoute::Source(press)
            if press.release_deadline().is_some_and(|end| Instant::now() >= end))
        {
            self.end_pointer_route();
        }
        let pending_query = matches!(
            &self.pointer_route,
            PointerRoute::Hit {
                source: Some(_),
                ..
            }
        );
        if self.pointer_route.waiting().is_some_and(|test| {
            !self.core.remote_allowed()
                || !self.core.input.focused()
                || self.core.switching.busy()
                || Instant::now() >= test.deadline
                || self.view.video.header().is_none_or(|h| {
                    !(test.current(h, Instant::now()) || (pending_query && test.translated(h)))
                })
        }) {
            self.abandon_pointer_gesture()?;
        }
        if let PointerRoute::Hit {
            test,
            source: Some(source),
        } = &self.pointer_route
            && test.awaiting_frame()
            && source.epoch() == self.core.input.epoch()
            && let Some(frame) = self
                .eligible_hit_frame(test)
                .filter(|h| test.translated(h))
                .cloned()
        {
            let request = self.query_hit(&frame, test.window, test.point)?;
            let PointerRoute::Hit {
                test,
                source: Some(source),
            } = &mut self.pointer_route
            else {
                unreachable!("query issued for a pending source press")
            };
            let Some(next) = source.reobserve(&self.view.viewer, request, &frame) else {
                return self.abandon_pointer_gesture();
            };
            **source = next;
            test.reissued(request, &frame);
        }
        Ok(())
    }

    fn drain_after_release(&mut self) -> Result<()> {
        let Some(r) = &self.released_input else {
            return Ok(());
        };
        let is_carrier = self.view.gesture_carrier == Some(r.attachment());
        let valid = self.core.remote_allowed()
            && self.core.input.focused()
            && self.core.input.synchronized()
            && self.core.input.epoch() == r.epoch()
            && !self.core.switching.busy()
            && (self.view.attachment == Some(r.attachment()) || is_carrier);
        if valid && (r.finished() || (is_carrier && r.accepted())) {
            // Geometry may still follow the released press. Fresh input uses
            // the frame it arrives on, just as it does when no drag preceded it.
            self.released_input = None;
            return Ok(());
        }
        if !valid || Instant::now() >= r.deadline {
            self.abandon_pointer_gesture()?;
            return Ok(());
        }
        if let Some(up) = r.ready_up() {
            // The final sampled MOVE is already on the same ordered stream.
            // Older Hosts need its acknowledgment before they can accept UP.
            let drop_target = (r.attachment(), r.landing());
            let request = self.core.send_bound_pointer(
                vec![0],
                r.mapping_id(),
                up,
                None,
                r.landing(),
                Instant::now(),
            )?;
            if let Some(request) = request {
                self.released_input
                    .as_mut()
                    .expect("pending release")
                    .sent(request);
                self.remember_drop_target(request, drop_target.0, drop_target.1);
                self.sent_caption_up(drop_target.0, request);
            } else {
                self.abandon_pointer_gesture()?;
            }
            return Ok(());
        }
        if !r.accepted() || !self.input_geometry_ready() {
            return Ok(());
        }
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        let Some((root, geometry, _)) = header.mapping.window() else {
            return Ok(());
        };
        if !self.core.windows.iter().any(|w| {
            w.window_id == root
                && w.visible
                && w.enabled
                && !w.minimized
                && w.geometry.layout_revision == geometry.layout_revision
                && w.geometry.position_revision == geometry.position_revision
                && w.geometry.client == geometry.client
                && w.geometry.window == geometry.window
        }) {
            return Ok(());
        }
        if r.following
            .iter()
            .any(|input| !r.same_point(*input, header))
        {
            self.abandon_pointer_gesture()?;
            return Ok(());
        }
        self.follow_source_drag();
        let following = self
            .released_input
            .take()
            .expect("validated release")
            .following;
        for input in following {
            self.physical_input(input)?;
        }
        Ok(())
    }
}

fn interruption_requires_release(
    release_pending: bool,
    route: &PointerRoute,
    input: &crate::input_state::InputState,
) -> bool {
    release_pending || route.owns_delivered_press() || input.has_forwarded_input()
}

fn source_landing_enabled(ordered_release: bool, source_landing: bool) -> bool {
    ordered_release && source_landing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_interruption_releases_only_input_which_reached_the_remote_side() {
        let frame = crate::test_support::header(1, 1);
        let pending_hit = PointerRoute::Hit {
            test: HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now()),
            source: Some(Box::new(viewer::SourceDrag::test_press())),
        };
        assert!(!interruption_requires_release(
            false,
            &pending_hit,
            &crate::input_state::InputState::default(),
        ));

        let mut source = viewer::SourceDrag::test_press();
        assert!(source.promote(
            anyremote_session::RequestId::new(6).unwrap(),
            true,
            true,
            Vec::new(),
            true,
        ));
        assert!(interruption_requires_release(
            false,
            &PointerRoute::Source(Box::new(source)),
            &crate::input_state::InputState::default(),
        ));

        let mut forwarded = crate::input_state::InputState::default();
        assert!(
            forwarded
                .pointer(
                    1,
                    Pointer::Button {
                        point: [18, 24],
                        button: Button::Left,
                        down: true,
                    },
                )
                .is_some()
        );
        assert!(interruption_requires_release(
            false,
            &PointerRoute::Direct,
            &forwarded,
        ));
        assert!(interruption_requires_release(
            true,
            &PointerRoute::Direct,
            &crate::input_state::InputState::default(),
        ));
    }

    #[test]
    fn source_landing_requires_the_ordered_release_it_depends_on() {
        assert!(source_landing_enabled(true, true));
        assert!(!source_landing_enabled(false, true));
        assert!(!source_landing_enabled(true, false));
        assert!(!source_landing_enabled(false, false));
    }

    #[test]
    fn only_a_promoted_route_owns_a_delivered_remote_press() {
        let frame = crate::test_support::header(1, 1);
        let test = HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now());
        assert!(!PointerRoute::Direct.owns_delivered_press());
        assert!(
            !PointerRoute::Hit {
                test: HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now()),
                source: Some(Box::new(viewer::SourceDrag::test_press())),
            }
            .owns_delivered_press()
        );
        assert!(!PointerRoute::Native(test).owns_delivered_press());

        let mut source = viewer::SourceDrag::test_press();
        assert!(source.promote(
            anyremote_session::RequestId::new(6).unwrap(),
            true,
            true,
            Vec::new(),
            true,
        ));
        let mut route = PointerRoute::Source(Box::new(source));
        assert!(route.owns_delivered_press());
        let PointerRoute::Source(press) = &mut route else {
            unreachable!()
        };
        assert!(press.move_at(10, [-540, 72], None));
        assert!(press.release(10, Instant::now()));
        assert!(!route.owns_delivered_press());

        let mapped = viewer::SourceDrag::test_mapped(
            anyremote_session::RequestId::new(7).unwrap(),
            10,
            4,
            crate::drag::PressOrigin {
                screen: [0, 0],
                local: [0, 0],
                image: [0, 0],
                pixels: [100, 100],
                extent: [100, 100],
            },
            anyremote_session::MappedPointerPoint {
                attachment: 10,
                mapping_id: 1,
                point: [0, 0],
            },
        );
        assert!(PointerRoute::Mapped(Box::new(mapped)).owns_delivered_press());
        assert!(
            PointerRoute::Activating {
                test: HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now()),
                press: Box::new(viewer::SourceDrag::test_press()),
            }
            .owns_delivered_press()
        );
    }

    #[test]
    fn source_hit_projects_the_live_caption_without_retiring_its_input() {
        // The ordinary Host returns WindowHitTest::Client with supports_root_drag.
        // This route owns the press even when mapped_pointer_gestures is unavailable.
        let mut route = PointerRoute::Source(Box::new(viewer::SourceDrag::test_press()));
        let mut window = crate::test_support::window(true, 1);
        window.geometry.window = [12, 0, 112, 100];
        window.geometry.client = window.geometry.window;
        window.geometry.position_revision += 1;
        let offer = ServerEvent::WindowChanged {
            window,
            root_translation: Some(anyremote_session::RootTranslation {
                attachment: 10,
                press: anyremote_session::RequestId::new(2).unwrap(),
                caption_drag: true,
            }),
        };
        assert!(route.holds_pointer_focus());
        assert!(route.caption_offer(&offer).is_some());
        route.stop_projection();
        assert!(route.caption_offer(&offer).is_none());
        let input = route.source().expect("source still owns the contact");
        assert!(input.original_point(10, Some([-490, 132])).is_some());
        assert!(input.release(10, Instant::now()));
        assert!(!route.holds_pointer_focus());
    }

    #[test]
    fn content_clicks_keep_open_text_leases_while_frame_gestures_close_them() {
        let frame = crate::test_support::header(1, 1);
        assert_eq!(
            PointerRoute::Direct.text_input_policy(),
            PointerTextPolicy::Ready
        );

        let pending_hit = PointerRoute::Hit {
            test: HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now()),
            source: Some(Box::new(viewer::SourceDrag::test_press())),
        };
        assert_eq!(pending_hit.text_input_policy(), PointerTextPolicy::KeepOpen);

        let activating = PointerRoute::Activating {
            test: HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now()),
            press: Box::new(viewer::SourceDrag::test_press()),
        };
        assert_eq!(activating.text_input_policy(), PointerTextPolicy::KeepOpen);

        let native =
            PointerRoute::Native(HitTest::new(5, 20, [18, 24], 10, &frame, Instant::now()));
        assert_eq!(native.text_input_policy(), PointerTextPolicy::Close);

        let mut source = viewer::SourceDrag::test_press();
        assert!(source.promote(
            anyremote_session::RequestId::new(6).unwrap(),
            true,
            true,
            Vec::new(),
            true,
        ));
        let mut route = PointerRoute::Source(Box::new(source));
        assert_eq!(route.text_input_policy(), PointerTextPolicy::KeepOpen);

        let PointerRoute::Source(press) = &mut route else {
            unreachable!()
        };
        assert!(press.move_at(10, [-540, 72], None));
        assert!(press.release(10, Instant::now()));
        assert_eq!(route.text_input_policy(), PointerTextPolicy::Ready);
    }

    #[test]
    fn pending_wheel_sums_touchpad_deltas_across_axes_without_overflow_loss() {
        let mut wheel = PendingWheel::new([10, 20], -12, false);
        wheel.add([12, 22], -18, false);
        wheel.add([14, 24], 6, true);
        wheel.add([16, 26], -10, false);

        // Both vertical and horizontal axes flush together in one 8 ms tick
        // instead of halving diagonal touchpad scroll cadence.
        assert_eq!(wheel.take_axes(), ([16, 26], Some(-40), Some(6)));
        assert!(wheel.is_empty());
        assert_eq!(wheel.take_axes(), ([16, 26], None, None));

        // Large accumulated delta splits cleanly across i16 bounds without loss.
        let mut big = PendingWheel::new([1, 2], i16::MAX, false);
        big.add([3, 4], 120, false);
        assert_eq!(big.take_axes(), ([3, 4], Some(i16::MAX), None));
        assert_eq!(big.take_axes(), ([3, 4], Some(120), None));
        assert!(big.is_empty());
    }

    #[test]
    fn stream_input_lane_dispatches_first_immediately_and_pipelines_at_120hz() {
        let t0 = Instant::now();
        let mut lane = StreamInputLane::default();
        assert!(lane.can_send(t0));
        assert_eq!(lane.next_deadline(false), None);

        // First sample fires with 0 ms delay; subsequent dense ticks coalesce
        // onto a one-shot 8 ms deadline without waiting for RTT ack.
        lane.record_sent(1, t0);
        assert!(!lane.can_send(t0 + Duration::from_millis(3)));
        assert_eq!(lane.next_deadline(false), None);
        assert_eq!(lane.next_deadline(true), Some(t0 + STREAM_INPUT_COALESCE));

        for i in 2..=MAX_STREAM_INPUT_IN_FLIGHT as u64 {
            let ti = t0 + STREAM_INPUT_COALESCE * (i as u32 - 1);
            assert!(lane.can_send(ti));
            lane.record_sent(i, ti);
        }
        // Full pipeline window blocks further sends until an ack returns.
        let t_full = t0 + STREAM_INPUT_COALESCE * (MAX_STREAM_INPUT_IN_FLIGHT as u32 + 2);
        assert!(!lane.can_send(t_full));
        assert_eq!(lane.next_deadline(true), None);

        assert!(lane.acknowledge(1));
        assert!(lane.can_send(t_full));
    }

    fn make_test_window(window_id: u64, foreground: bool) -> anyremote_session::WindowInfo {
        let mut w = crate::test_support::window(foreground, 1);
        w.window_id = window_id;
        w.app_id = 100;
        w.title = format!("win-{window_id}");
        w.mode = Some(anyremote_session::WindowMode::Normal);
        w.geometry.window = [0, 0, 400, 300];
        w.geometry.client = [0, 0, 400, 300];
        w
    }

    fn make_test_header(
        attachment: u64,
        window: &anyremote_session::WindowInfo,
        mapping_id: u64,
    ) -> VideoHeader {
        let mut h = crate::test_support::header(mapping_id, 1);
        h.attachment = attachment;
        h.stream_id = attachment;
        h.size = [400, 300];
        if let anyremote_session::media::ViewMapping::Window {
            window_id,
            geometry,
            surfaces,
        } = &mut h.mapping
        {
            *window_id = window.window_id;
            *geometry = window.geometry.clone();
            surfaces[0].window_id = window.window_id;
            surfaces[0].foreground = window.foreground;
            surfaces[0].geometry = window.geometry.clone();
        }
        h
    }

    fn make_surface_point(
        header: &VideoHeader,
        point: [i32; 2],
        contact: u64,
        buttons: usize,
    ) -> viewer::SurfacePoint {
        viewer::SurfacePoint::test_surface_sample(header, point, contact, buttons)
    }

    fn make_ready_client(
        mapped_gestures: bool,
    ) -> (Client, mpsc::Receiver<Outgoing>, VideoHeader, VideoHeader) {
        let viewer = Viewer::new(true, true).expect("test viewer");
        let device = Device::new(DevicePolicy::Warp).expect("warp device");
        let decoder_options = DecoderOptions {
            backend: DecoderBackend::Software,
            ..DecoderOptions::default()
        };
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let (tx, mut rx) = mpsc::channel::<Outgoing>(512);
        let frames = Arc::new(Mutex::new(FrameQueue::new()));
        let views = Views::new(device.clone(), decoder_options.clone(), wake.clone(), None);
        let video =
            VideoView::new(device, decoder_options, frames.clone(), wake.clone()).expect("video");
        let audio = crate::playback::Output::new(wake.clone());

        let mut client = Client {
            core: ClientCore::new(None),
            exchange: None,
            ime: crate::ime::Ime::default(),
            view: ViewSlot {
                video,
                viewer,
                frames,
                attachment: None,
                window_id: None,
                last_reported_placement: None,
                restored_hint_maximized: None,
                gesture_carrier: None,
                layout: None,
                parked_presentation: viewport_state::Presentation::Unrestricted,
                picture: Default::default(),
                selection_press: None,
                configured: false,
                background_once: false,
                reopening_background: false,
                related_foreground_once: false,
                related_born_foreground: false,
                related_dragging: false,
                focus_after_drag: false,
                modes: Default::default(),
            },
            views,
            audio,
            microphone: Default::default(),
            wake,
            audio_enabled: false,
            network: tx,
            telemetry: Arc::new(network::NetTelemetry::new()),
            last_user_activity: None,
            last_freeze_dump: None,
            // SAFETY: current thread owns the hidden test viewer HWND.
            thread_id: unsafe { GetCurrentThreadId() },
            last_status: String::new(),
            running: true,
            defer_window_focus: true,
            observer: None,
            shown: None,
            desktop_picture: None,
            reported_attachment: None,
            pointer_route: PointerRoute::Direct,
            released_input: None,
            recent_client_hit: None,
            caption_snap: None,
            caption_menu: None,
            pending_touch_replay: std::collections::VecDeque::new(),
            mapped_input: Default::default(),
            viewport: ViewportState::default(),
            restoration: None,
            drag: Default::default(),
            recovering_picture: false,
            ime_unavailable: false,
            pending_hover: None,
            hover_lane: Default::default(),
            last_sent_hover: None,
            pending_hover_wheel: None,
            hover_wheel_lane: Default::default(),
            pending_focused_move: None,
            focused_move_lane: Default::default(),
            last_sent_focused_move: None,
            pending_focused_wheel: None,
            focused_wheel_lane: Default::default(),
            transient_popup_focused: false,
            last_media_error_log: None,
            suppressed_media_errors: 0,
            diag_cursor: crate::diagnostic_head_seq(),
            diag_wire: None,
            diag_flush_at: None,
            last_key_was_native: false,
            stale_owned_since: None,
            pending_topology_notify_at: None,
            suppress_position_report_until: None,
            directory_dirty: false,
            last_directory: None,
        };

        let now = Instant::now();
        client.core.connected_for_test(1, 1);
        client.core.hover_pointer = true;
        client.core.mapped_pointer_gestures = mapped_gestures;

        let win_active = make_test_window(10, true);
        let win_parked = make_test_window(20, false);
        client.core.windows = vec![win_active.clone(), win_parked.clone()];

        let att_active = anyremote_session::Attachment {
            id: 1,
            connection_id: 1,
            target: anyremote_session::ViewTarget::Window {
                app_id: 100,
                window_id: 10,
            },
        };
        let att_parked = anyremote_session::Attachment {
            id: 2,
            connection_id: 1,
            target: anyremote_session::ViewTarget::Window {
                app_id: 100,
                window_id: 20,
            },
        };
        client
            .core
            .retained
            .insert(att_active.id, att_active.clone());
        client
            .core
            .retained
            .insert(att_parked.id, att_parked.clone());
        client.core.attachment = Some(att_active.clone());
        client.view.attachment = Some(att_active.id);

        let hdr_active = make_test_header(att_active.id, &win_active, 11);
        let hdr_parked = make_test_header(att_parked.id, &win_parked, 22);
        client.view.video.set_test_header(hdr_active.clone());

        client.core.input.focus(true);
        client.core.reset_input(0, now).unwrap();
        let reset_wire = client.core.last_wire_for_test();
        let epoch = client.core.input.epoch();
        client.apply_effects().unwrap();
        while rx.try_recv().is_ok() {}
        client
            .core
            .server(
                ServerEvent::InputResult {
                    request_id: anyremote_session::RequestId::new(reset_wire).unwrap(),
                    attachment: att_active.id,
                    sequence: Some(1),
                    outcome: anyremote_session::InputOutcome::Accepted,
                    state: Some(anyremote_session::InputSnapshot {
                        keyboard: anyremote_session::KeyboardState {
                            epoch,
                            synchronized: true,
                            pressed: Vec::new(),
                        },
                        buttons: Vec::new(),
                    }),
                    cleanup: None,
                },
                now,
            )
            .unwrap();
        client.apply_effects().unwrap();
        while rx.try_recv().is_ok() {}

        (client, rx, hdr_active, hdr_parked)
    }

    fn drain_inputs(rx: &mut mpsc::Receiver<Outgoing>) -> Vec<anyremote_session::InputRequest> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Outgoing::Input(req) = msg {
                out.push(req);
            }
        }
        out
    }

    #[test]
    fn rapid_focused_move_burst_and_stop_always_flushes_latest_point() {
        let (mut client, mut rx, hdr, _) = make_ready_client(false);

        // First move dispatches immediately; subsequent burst points coalesce
        // into `pending_focused_move` keeping only the latest point.
        client
            .native_pointer(viewer::Event::Move(make_surface_point(
                &hdr,
                [10, 10],
                0,
                0,
            )))
            .unwrap();
        client.apply_effects().unwrap();
        let first = drain_inputs(&mut rx);
        assert_eq!(first.len(), 1);
        assert!(matches!(
            first[0].command,
            InputCommand::PointerMove {
                point: [10, 10],
                ..
            }
        ));

        for x in [20, 35, 50, 95] {
            client
                .native_pointer(viewer::Event::Move(make_surface_point(&hdr, [x, 40], 0, 0)))
                .unwrap();
        }
        client.apply_effects().unwrap();
        assert!(drain_inputs(&mut rx).is_empty());
        assert_eq!(client.pending_focused_move, Some([95, 40]));
        assert!(client.stream_input_deadline().is_some());

        // Simulate coalesce window expiry: latest point [95, 40] MUST flush.
        client.focused_move_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(1));
        client.flush_focused_move().unwrap();
        client.apply_effects().unwrap();
        let flushed = drain_inputs(&mut rx);
        assert_eq!(flushed.len(), 1);
        assert!(matches!(
            flushed[0].command,
            InputCommand::PointerMove {
                point: [95, 40],
                ..
            }
        ));
        assert_eq!(client.pending_focused_move, None);

        // Saturate all 8 in-flight slots, enqueue a final move, then ack one
        // slot -> latest point MUST flush on recovery.
        for i in 100..100 + MAX_STREAM_INPUT_IN_FLIGHT as u64 {
            client.focused_move_lane.in_flight.push_back(i);
        }
        client
            .native_pointer(viewer::Event::Move(make_surface_point(
                &hdr,
                [180, 120],
                0,
                0,
            )))
            .unwrap();
        client.apply_effects().unwrap();
        assert!(drain_inputs(&mut rx).is_empty());
        assert_eq!(client.pending_focused_move, Some([180, 120]));
        assert_eq!(client.stream_input_deadline(), None);

        client.focused_move_lane.in_flight.clear();
        client.focused_move_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(1));
        client.flush_focused_move().unwrap();
        client.apply_effects().unwrap();
        let recovered = drain_inputs(&mut rx);
        assert_eq!(recovered.len(), 1);
        assert!(matches!(
            recovered[0].command,
            InputCommand::PointerMove {
                point: [180, 120],
                ..
            }
        ));
    }

    #[test]
    fn transient_guards_preserve_latest_move_hover_and_wheel_without_busy_spin() {
        let (mut client, mut rx, hdr, hdr_parked) = make_ready_client(false);

        // 1. Focused move & wheel blocked by transient viewport wait (`!input_geometry_ready`):
        //    must NOT be dropped by flush_* and must NOT arm a past deadline.
        client.pending_focused_move = Some([60, 70]);
        client.pending_focused_wheel = Some(PendingWheel::new([60, 70], -120, false));
        client.focused_move_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(5));
        client.focused_wheel_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(5));
        client.viewport.wait_for(viewport_state::FrameFloor {
            target: viewport_state::Target {
                attachment: hdr.attachment,
                root: 10,
            },
            mapping: hdr.mapping_id + 1,
        });
        assert!(!client.input_geometry_ready());
        client.flush_focused_move().unwrap();
        client.flush_focused_wheel().unwrap();
        assert_eq!(client.pending_focused_move, Some([60, 70]));
        assert!(client.pending_focused_wheel.is_some());
        assert_eq!(
            client.stream_input_deadline(),
            None,
            "blocked transient lane must not busy-spin on a past coalesce deadline"
        );

        // Once viewport clears, both preserved move and wheel flush cleanly.
        client.viewport = ViewportState::default();
        client.flush_focused_move().unwrap();
        client.flush_focused_wheel().unwrap();
        client.apply_effects().unwrap();
        let sent = drain_inputs(&mut rx);
        assert!(sent.iter().any(|r| matches!(
            r.command,
            InputCommand::PointerMove {
                point: [60, 70],
                ..
            }
        )));
        assert!(sent.iter().any(|r| matches!(
            r.command,
            InputCommand::Wheel {
                point: [60, 70],
                delta: -120,
                horizontal: false,
                ..
            }
        )));
        assert_eq!(client.pending_focused_move, None);
        assert!(client.pending_focused_wheel.is_none());

        // 2. Unfocused hover & hover-wheel blocked by transient `PointerRoute::Hit`
        //    (and when `core.send_hover` would return `Ok(None)`): preserved and
        //    flushed once `Direct` returns.
        client.pending_hover = Some((hdr_parked.attachment, hdr_parked.mapping_id, [88, 99]));
        client.pending_hover_wheel = Some(PendingHoverWheel {
            attachment: hdr_parked.attachment,
            mapping_id: hdr_parked.mapping_id,
            wheel: PendingWheel::new([88, 99], 60, true),
        });
        client.pointer_route = PointerRoute::Hit {
            test: HitTest::new(99, 10, [10, 10], 1, &hdr, Instant::now()),
            source: None,
        };
        client.flush_hover().unwrap();
        client.flush_hover_wheel().unwrap();
        assert_eq!(
            client.pending_hover,
            Some((hdr_parked.attachment, hdr_parked.mapping_id, [88, 99]))
        );
        assert!(client.pending_hover_wheel.is_some());
        assert_eq!(client.stream_input_deadline(), None);

        client.pointer_route = PointerRoute::Direct;
        client.flush_hover().unwrap();
        client.flush_hover_wheel().unwrap();
        client.apply_effects().unwrap();
        let hover_sent = drain_inputs(&mut rx);
        assert!(
            hover_sent
                .iter()
                .any(|r| r.attachment == hdr_parked.attachment
                    && matches!(
                        r.command,
                        InputCommand::Hover {
                            point: [88, 99],
                            ..
                        }
                    ))
        );
        assert!(
            hover_sent
                .iter()
                .any(|r| r.attachment == hdr_parked.attachment
                    && matches!(
                        r.command,
                        InputCommand::HoverWheel {
                            point: [88, 99],
                            delta: 60,
                            horizontal: true,
                            ..
                        }
                    ))
        );
        assert_eq!(client.pending_hover, None);
        assert!(client.pending_hover_wheel.is_none());
    }

    #[test]
    fn post_drag_source_release_tail_does_not_drop_move_hover_or_wheel() {
        let (mut client, mut rx, hdr, hdr_parked) = make_ready_client(false);

        // Simulate the 2-second post-UP `PointerRoute::Source` geometry tail
        // where `holds_pointer_focus()` is false.
        let mut source = viewer::SourceDrag::test_press();
        assert!(source.promote(
            anyremote_session::RequestId::new(6).unwrap(),
            true,
            true,
            Vec::new(),
            true,
        ));
        assert!(source.move_at(10, [-540, 72], None));
        assert!(source.release(10, Instant::now()));
        client.pointer_route = PointerRoute::Source(Box::new(source));
        assert!(!client.pointer_route.holds_pointer_focus());

        client
            .native_pointer(viewer::Event::Move(make_surface_point(
                &hdr,
                [140, 150],
                0,
                0,
            )))
            .unwrap();
        client
            .queue_unfocused_hover(
                hdr_parked.attachment,
                &hdr_parked,
                make_surface_point(&hdr_parked, [42, 43], 0, 0),
            )
            .unwrap();
        client
            .send_unfocused_wheel(
                hdr_parked.attachment,
                &hdr_parked,
                make_surface_point(&hdr_parked, [42, 43], 0, 0),
                -120,
                false,
            )
            .unwrap();
        client.apply_effects().unwrap();
        let sent = drain_inputs(&mut rx);
        assert!(sent.iter().any(|r| matches!(
            r.command,
            InputCommand::PointerMove {
                point: [140, 150],
                ..
            }
        )));
        assert!(sent.iter().any(|r| r.attachment == hdr_parked.attachment
            && matches!(
                r.command,
                InputCommand::Hover {
                    point: [42, 43],
                    ..
                }
            )));
        assert!(sent.iter().any(|r| r.attachment == hdr_parked.attachment
            && matches!(
                r.command,
                InputCommand::HoverWheel {
                    point: [42, 43],
                    delta: -120,
                    horizontal: false,
                    ..
                }
            )));
    }

    #[test]
    fn move_immediately_followed_by_click_flushes_final_move_before_down_without_stranding() {
        let (mut client, mut rx, hdr, _) = make_ready_client(false);

        // Move #1 dispatches immediately; Move #2 coalesces into pending_focused_move.
        client
            .native_pointer(viewer::Event::Move(make_surface_point(
                &hdr,
                [20, 20],
                0,
                0,
            )))
            .unwrap();
        client
            .native_pointer(viewer::Event::Move(make_surface_point(
                &hdr,
                [80, 90],
                0,
                0,
            )))
            .unwrap();
        client.apply_effects().unwrap();
        let initial = drain_inputs(&mut rx);
        assert_eq!(initial.len(), 1);
        assert_eq!(client.pending_focused_move, Some([80, 90]));

        // Click immediately within the 8 ms coalesce window -> [80, 90] move
        // MUST flush right BEFORE Button DOWN, and pending_focused_move MUST
        // be cleared so it cannot strand across the press/drag.
        client
            .native_pointer(viewer::Event::Button(
                make_surface_point(&hdr, [80, 90], 1, 1),
                Button::Left,
                true,
            ))
            .unwrap();
        client.apply_effects().unwrap();
        let sent = drain_inputs(&mut rx);
        assert_eq!(sent.len(), 2);
        assert!(matches!(
            sent[0].command,
            InputCommand::PointerMove {
                point: [80, 90],
                ..
            }
        ));
        assert!(matches!(
            sent[1].command,
            InputCommand::Button {
                point: [80, 90],
                button: anyremote_session::Button::Left,
                down: true,
                ..
            }
        ));
        assert_eq!(client.pending_focused_move, None);
    }

    #[test]
    fn post_up_trailing_move_during_mapped_drain_flushes_after_up_without_overtaking() {
        let (mut client, mut rx, hdr, _) = make_ready_client(true);
        let mapped = viewer::SourceDrag::test_mapped(
            anyremote_session::RequestId::new(7).unwrap(),
            5,
            client.core.input.epoch(),
            crate::drag::PressOrigin {
                screen: [10, 10],
                local: [10, 10],
                image: [10, 10],
                pixels: hdr.size,
                extent: hdr.size,
            },
            anyremote_session::MappedPointerPoint {
                attachment: hdr.attachment,
                mapping_id: hdr.mapping_id,
                point: [10, 10],
            },
        );
        client.pointer_route = PointerRoute::Mapped(Box::new(mapped));
        // Simulate an active LMB owned by the mapped press.
        client.core.input.commit_pointer(Pointer::Button {
            point: [10, 10],
            button: Button::Left,
            down: true,
        });

        // Queue a trailing move with contact == 0 right after physical UP
        // while `PointerRoute::Mapped` is still finishing -> must NOT be
        // dropped and must NOT overtake the unfinished UP.
        client
            .mapped_pointer_event(viewer::Event::Move(make_surface_point(
                &hdr,
                [210, 160],
                0,
                0,
            )))
            .unwrap();
        client.apply_effects().unwrap();
        assert!(
            drain_inputs(&mut rx).is_empty(),
            "trailing move must not overtake an unfinished mapped UP"
        );
        assert_eq!(client.pending_focused_move, Some([210, 160]));

        // Now deliver the mapped UP: UP sends first, then `drain_mapped_input`
        // automatically flushes the buffered trailing move [210, 160] after UP!
        let mut up = make_surface_point(&hdr, [10, 10], 5, 0);
        up.screen = Some([10, 10]);
        client
            .mapped_pointer_event(viewer::Event::Button(up, Button::Left, false))
            .unwrap();
        client.apply_effects().unwrap();
        let sent = drain_inputs(&mut rx);
        assert_eq!(sent.len(), 2);
        assert!(matches!(
            sent[0].command,
            InputCommand::Button {
                button: anyremote_session::Button::Left,
                down: false,
                ..
            }
        ));
        assert!(matches!(
            sent[1].command,
            InputCommand::PointerMove {
                point: [210, 160],
                ..
            }
        ));
        assert_eq!(client.pending_focused_move, None);
    }

    #[test]
    fn arming_preserves_trailing_move_and_view_switch_clears_stale_hover() {
        let (mut client, mut rx, hdr, hdr_parked) = make_ready_client(false);

        // Simulate transient arming (e.g. Activate in flight while user moves).
        client
            .core
            .activate(0, hdr.mapping_id, Instant::now())
            .unwrap();
        assert!(client.core.input.arming());
        client
            .forward_pointer(&hdr, Pointer::Move([111, 222]))
            .unwrap();
        assert_eq!(client.pending_focused_move, Some([111, 222]));
        // `flush_focused_move` during arming must preserve the move (not clear it).
        client.flush_focused_move().unwrap();
        assert_eq!(client.pending_focused_move, Some([111, 222]));
        assert_eq!(client.stream_input_deadline(), None);

        // Stale pending hover must be cleared on `cancel_pointer_gesture` (view
        // switch / focus loss) so the cursor never teleports back afterwards.
        client.pending_hover = Some((hdr_parked.attachment, hdr_parked.mapping_id, [15, 25]));
        client.cancel_pointer_gesture();
        assert_eq!(client.pending_hover, None);
        assert_eq!(client.pending_focused_move, None);
        let _ = drain_inputs(&mut rx);
    }

    #[test]
    fn diagonal_wheel_flush_preserves_second_axis_when_only_one_lane_slot_remains() {
        let (mut client, mut rx, _hdr, _) = make_ready_client(false);

        // Fill 7 of 8 slots so only 1 slot remains in `focused_wheel_lane`.
        for i in 200..200 + (MAX_STREAM_INPUT_IN_FLIGHT as u64 - 1) {
            client.focused_wheel_lane.in_flight.push_back(i);
        }
        client.focused_wheel_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(1));
        let mut wheel = PendingWheel::new([120, 140], -30, false);
        wheel.add([120, 140], 15, true);
        client.pending_focused_wheel = Some(wheel);

        client.flush_focused_wheel().unwrap();
        client.apply_effects().unwrap();
        let first = drain_inputs(&mut rx);
        assert_eq!(first.len(), 1);
        assert!(matches!(
            first[0].command,
            InputCommand::Wheel {
                point: [120, 140],
                delta: -30,
                horizontal: false,
                ..
            }
        ));
        // Horizontal axis must remain preserved until a lane slot opens.
        assert_eq!(
            client
                .pending_focused_wheel
                .map(|p| (p.point, p.peek_axis(false), p.peek_axis(true))),
            Some(([120, 140], None, Some(15)))
        );

        // Acknowledge one slot and advance past coalesce window -> horizontal flushes.
        client.focused_wheel_lane.in_flight.pop_front();
        client.focused_wheel_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(1));
        client.flush_focused_wheel().unwrap();
        client.apply_effects().unwrap();
        let second = drain_inputs(&mut rx);
        assert_eq!(second.len(), 1);
        assert!(matches!(
            second[0].command,
            InputCommand::Wheel {
                point: [120, 140],
                delta: 15,
                horizontal: true,
                ..
            }
        ));
        assert_eq!(client.pending_focused_wheel, None);
    }

    #[test]
    fn hover_and_hover_wheel_survive_transient_view_transition_and_retire_on_close() {
        let (mut client, mut rx, _, hdr_parked) = make_ready_client(false);

        client
            .queue_unfocused_hover(
                hdr_parked.attachment,
                &hdr_parked,
                make_surface_point(&hdr_parked, [50, 60], 0, 0),
            )
            .unwrap();
        client.apply_effects().unwrap();
        assert_eq!(drain_inputs(&mut rx).len(), 1);

        // Queue newer hover & wheel while request slots are transiently full
        // (`pending_count >= STREAM_INPUT_PENDING_LIMIT` / `send_hover -> Ok(None)`):
        // neither may be dropped or arm a busy-spin deadline.
        client.pending_hover = Some((hdr_parked.attachment, hdr_parked.mapping_id, [75, 85]));
        client.pending_hover_wheel = Some(PendingHoverWheel {
            attachment: hdr_parked.attachment,
            mapping_id: hdr_parked.mapping_id,
            wheel: PendingWheel::new([75, 85], -40, false),
        });
        client.hover_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(1));
        client.hover_wheel_lane.last_sent =
            Some(Instant::now() - STREAM_INPUT_COALESCE - Duration::from_millis(1));

        // Simulate retired attachment: pending hover/wheel must drop cleanly
        // instead of hanging forever.
        client.core.retained.remove(&hdr_parked.attachment);
        client.flush_hover().unwrap();
        client.flush_hover_wheel().unwrap();
        assert_eq!(client.pending_hover, None);
        assert_eq!(client.pending_hover_wheel, None);
        assert_eq!(client.stream_input_deadline(), None);
    }

    #[test]
    fn selection_press_replay_delivers_down_up_then_trailing_move_in_order() {
        let (mut client, mut rx, hdr, _) = make_ready_client(false);
        let now = Instant::now();
        let p1 = [40, 50];
        let p2 = [180, 190];

        // Build a buffered SelectionPress containing [Down(p1), Up(p1)] plus
        // the post-click trailing move `p2` stored in `pending_focused_move`.
        let mut press = viewer::SelectionPress::start(
            make_surface_point(&hdr, p1, 3, 1),
            Button::Left,
            false,
            &hdr,
            now,
        )
        .expect("selection press started");
        assert!(press.observe(
            &viewer::Event::Button(make_surface_point(&hdr, p1, 3, 0), Button::Left, false),
            &hdr,
            now,
        ));
        assert!(press.observe(
            &viewer::Event::Move(make_surface_point(&hdr, p2, 0, 0)),
            &hdr,
            now,
        ));
        client.pending_focused_move = Some(p2);

        let events = press.events(&hdr, now).expect("valid selection events");
        client.replay_selection_events(events).unwrap();
        client.apply_effects().unwrap();

        let sent = drain_inputs(&mut rx);
        assert_eq!(sent.len(), 3, "expected Down(p1) -> Up(p1) -> Move(p2)");
        assert!(matches!(
            sent[0].command,
            InputCommand::Button {
                point: [40, 50],
                button: anyremote_session::Button::Left,
                down: true,
                ..
            }
        ));
        assert!(matches!(
            sent[1].command,
            InputCommand::Button {
                point: [40, 50],
                button: anyremote_session::Button::Left,
                down: false,
                ..
            }
        ));
        assert!(matches!(
            sent[2].command,
            InputCommand::PointerMove {
                point: [180, 190],
                ..
            }
        ));
        assert_eq!(client.pending_focused_move, None);
    }

    #[test]
    fn arming_click_clears_stale_move_and_avoids_duplicate_trailing_move() {
        let (mut client, mut rx, hdr, _) = make_ready_client(false);
        let now = Instant::now();
        let p1 = [25, 30];
        let p2 = [90, 100];
        let p3 = [200, 210];

        // Enter arming (`ActivationOutcome::NotForeground` -> `ClickMapping`).
        client.core.activate(0, hdr.mapping_id, now).unwrap();
        let act_wire = client.core.last_wire_for_test();
        client.apply_effects().unwrap();
        while rx.try_recv().is_ok() {}
        let mut bg_win = client.core.windows[0].clone();
        bg_win.foreground = false;
        client
            .core
            .server(
                ServerEvent::Activation {
                    request_id: anyremote_session::RequestId::new(act_wire).unwrap(),
                    attachment: hdr.attachment,
                    outcome: anyremote_session::ActivationOutcome::NotForeground,
                    window: bg_win,
                },
                now,
            )
            .unwrap();
        assert!(client.core.input.arming());

        // Move(p1) -> Down(p2) -> Up(p2) -> Move(p3) all arrive while arming.
        client.forward_pointer(&hdr, Pointer::Move(p1)).unwrap();
        assert_eq!(client.pending_focused_move, Some(p1));

        client
            .forward_pointer(
                &hdr,
                Pointer::Button {
                    point: p2,
                    button: Button::Left,
                    down: true,
                },
            )
            .unwrap();
        assert_eq!(
            client.pending_focused_move, None,
            "click during arming must clear stale pre-click move p1"
        );
        assert!(client.core.input.click_in_progress());

        client
            .forward_pointer(
                &hdr,
                Pointer::Button {
                    point: p2,
                    button: Button::Left,
                    down: false,
                },
            )
            .unwrap();
        client.forward_pointer(&hdr, Pointer::Move(p3)).unwrap();
        assert_eq!(
            client.pending_focused_move, None,
            "Move(p3) after queued click must stay exclusively in core.input.gesture without duplicating in pending_focused_move"
        );

        // Advance frame past mapping barrier -> poll emits BeginClick(p2).
        let mut hdr2 = hdr.clone();
        hdr2.mapping_id += 1;
        client.view.video.set_test_header(hdr2.clone());
        client.flush_pointer().unwrap();
        let sent_click = drain_inputs(&mut rx);
        assert_eq!(sent_click.len(), 1);
        let InputCommand::BeginClick {
            sequence: click_seq,
            point: [90, 100],
            button: anyremote_session::Button::Left,
            ..
        } = sent_click[0].command
        else {
            panic!(
                "expected BeginClick at [90, 100], got {:?}",
                sent_click[0].command
            );
        };
        let click_wire = sent_click[0].id;
        let epoch = client.core.input.epoch();

        // Acknowledge BeginClick and present next foreground frame -> poll
        // drains Up(p2) and Move(p3) ONCE, with no stale p1 and no duplicate p3.
        client.core.windows[0].foreground = true;
        client
            .core
            .server(
                ServerEvent::InputResult {
                    request_id: click_wire,
                    attachment: hdr.attachment,
                    sequence: Some(click_seq),
                    outcome: anyremote_session::InputOutcome::Accepted,
                    state: Some(anyremote_session::InputSnapshot {
                        keyboard: anyremote_session::KeyboardState {
                            epoch,
                            synchronized: true,
                            pressed: Vec::new(),
                        },
                        buttons: vec![anyremote_session::Button::Left],
                    }),
                    cleanup: None,
                },
                now,
            )
            .unwrap();
        let mut hdr3 = hdr2.clone();
        hdr3.mapping_id += 1;
        client.view.video.set_test_header(hdr3);
        client.flush_pointer().unwrap();
        client.flush_focused_move().unwrap();
        client.apply_effects().unwrap();

        let tail = drain_inputs(&mut rx);
        assert_eq!(
            tail.len(),
            2,
            "expected exactly Up(p2) followed by single Move(p3), got {tail:?}"
        );
        assert!(matches!(
            tail[0].command,
            InputCommand::Button {
                point: [90, 100],
                button: anyremote_session::Button::Left,
                down: false,
                ..
            }
        ));
        assert!(matches!(
            tail[1].command,
            InputCommand::PointerMove {
                point: [200, 210],
                ..
            }
        ));
    }

    #[test]
    fn focused_wheel_over_parked_landing_routes_as_hover_wheel() {
        let (mut client, mut rx, _hdr_active, hdr_parked) = make_ready_client(false);
        // Populate a parked ViewSlot with `hdr_parked` so landing resolution
        // validates against the parked window's live presented header.
        let parked_viewer = Viewer::new(true, true).expect("parked test viewer");
        let parked_device = Device::new(DevicePolicy::Warp).expect("warp device");
        let parked_frames = Arc::new(Mutex::new(FrameQueue::new()));
        let mut parked_video = VideoView::new(
            parked_device,
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..DecoderOptions::default()
            },
            parked_frames.clone(),
            client.wake.clone(),
        )
        .expect("parked video");
        parked_video.set_test_header(hdr_parked.clone());
        client.views.parked.insert(
            hdr_parked.attachment,
            ViewSlot {
                video: parked_video,
                viewer: parked_viewer,
                frames: parked_frames,
                attachment: Some(hdr_parked.attachment),
                window_id: Some(20),
                last_reported_placement: None,
                restored_hint_maximized: None,
                gesture_carrier: None,
                layout: None,
                parked_presentation: viewport_state::Presentation::Unrestricted,
                picture: Default::default(),
                selection_press: None,
                configured: true,
                background_once: false,
                reopening_background: false,
                related_foreground_once: false,
                related_born_foreground: false,
                related_dragging: false,
                focus_after_drag: false,
                modes: Default::default(),
            },
        );

        // Simulate Windows delivering WM_MOUSEWHEEL to the focused active viewer
        // while the cursor sits outside its frame over a parked mapped window.
        let mut sample = viewer::SurfacePoint::default();
        sample.landing = Some(anyremote_session::MappedPointerPoint {
            attachment: hdr_parked.attachment,
            mapping_id: hdr_parked.mapping_id,
            point: [42, 84],
        });
        client
            .ordinary_pointer(viewer::Event::Wheel(sample, -120, false))
            .unwrap();
        client.apply_effects().unwrap();
        let sent = drain_inputs(&mut rx);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].attachment, hdr_parked.attachment);
        assert!(matches!(
            sent[0].command,
            InputCommand::HoverWheel {
                mapping_id,
                point: [42, 84],
                delta: -120,
                horizontal: false,
            } if mapping_id == hdr_parked.mapping_id
        ));
    }
}
