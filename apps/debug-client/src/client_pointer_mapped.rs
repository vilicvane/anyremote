//! Ordered native input for a Host that accepts press-bound destinations.
//! The origin is fixed at DOWN. Only the landing changes as the cursor moves.
use super::*;
use crate::viewer::SurfacePoint;
#[cfg(test)]
use anyremote_session::RequestId;
use anyremote_session::{MappedPointerPoint, PointerGestureSample};
use std::collections::VecDeque;

enum Step {
    Down {
        sample: SurfacePoint,
        frame: Box<VideoHeader>,
        button: Button,
    },
    Move(SurfacePoint),
    Up(SurfacePoint, Button),
    Wheel(SurfacePoint, i16, bool),
    Key(RawKey),
    AfterKeys {
        attachment: u64,
        epoch: u64,
        input: PhysicalInput,
    },
}

#[derive(Default)]
pub(in crate::client) struct MappedInput {
    // Preserve actual native samples and transitions while credit or a prior
    // keyboard batch is outstanding. Native events already fit the same bound.
    steps: VecDeque<Step>,
}

impl MappedInput {
    pub(super) fn clear(&mut self) {
        self.steps.clear();
    }

    pub(in crate::client) fn has_pending(&self) -> bool {
        !self.steps.is_empty()
    }

    fn next_step(
        &mut self,
        route: &PointerRoute,
        owns_button: impl FnOnce(Button) -> bool,
    ) -> Option<Step> {
        // Windows can report a new position on button-up without a final
        // WM_MOUSEMOVE. Send that displacement while the button is still
        // down. Leave UP queued so it observes normal stream backpressure.
        if let Some(Step::Up(sample, button)) = self.steps.front()
            && let PointerRoute::Mapped(press) = route
            && !press.origin_released()
            && sample.contact == press.contact()
            && owns_button(*button)
            && let Some(screen) = sample.screen
            && press
                .mapped_release_displacement(sample.contact, screen, sample.landing)
                .is_some()
        {
            return Some(Step::Move(*sample));
        }
        self.steps.pop_front()
    }
}

impl Client {
    pub(in crate::client) fn should_wait_for_keys(&self) -> bool {
        self.core.input.has_unsent_keys() || !self.mapped_input.steps.is_empty()
    }

    pub(super) fn queue_after_keys(&mut self, input: PhysicalInput) -> Result<()> {
        self.queue_mapped_step(Step::AfterKeys {
            attachment: self
                .core
                .active_input_attachment()
                .context("no active attachment")?,
            epoch: self.core.input.epoch(),
            input,
        })
    }
    fn supports_mapped_input(&self) -> bool {
        self.observer.is_some()
            && self.core.mapped_pointer_gestures
            && (self
                .core
                .attachment
                .as_ref()
                .is_some_and(|a| a.target.window_id().is_some())
                || self.core.retained_gesture().is_some())
    }

    /// A mapped DOWN may start only while no root, activation, native-frame or
    /// released-projection owner still exists. Other routes keep their own
    /// physical ordering and can queue a later press behind their release.
    pub(super) fn routes_mapped_pointer(&self) -> bool {
        self.supports_mapped_input()
            && owns_mapped_pointer(&self.pointer_route, self.released_input.is_some())
    }

    /// A changed/retired mapped target is distinct from a true local gap.
    /// The host performs the final live permission, scene and native hit checks.
    fn check_landing(&self, landing: Option<MappedPointerPoint>) -> Result<()> {
        let Some(over) = landing else { return Ok(()) };
        let frame = self
            .views
            .landing_view(&self.view, over.attachment)
            .and_then(|slot| slot.video.header())
            .context("drag destination retired")?;
        ensure!(
            eligible_landing(frame, over) && self.core.accepts_view_frame(frame),
            "drag destination is no longer an eligible mapping"
        );
        Ok(())
    }

    pub(in crate::client) fn native_key(&mut self, key: RawKey) -> Result<()> {
        if self.supports_mapped_input()
            && (matches!(self.pointer_route, PointerRoute::Mapped(_))
                || !self.mapped_input.steps.is_empty())
        {
            self.queue_mapped_step(Step::Key(key))
        } else {
            self.physical_input(PhysicalInput::Key(key))
        }
    }

    pub(super) fn mapped_pointer_event(&mut self, event: viewer::Event) -> Result<()> {
        let step = match event {
            viewer::Event::Button(p, button, true) => {
                let Some(frame) = self.view.video.header() else {
                    return Ok(());
                };
                if (!matches!(self.pointer_route, PointerRoute::Mapped(_))
                    && !self.input_geometry_ready())
                    || !self.core.input.focused()
                    || self.core.switching.busy()
                {
                    return Ok(());
                }
                Step::Down {
                    sample: p,
                    frame: Box::new(frame.clone()),
                    button,
                }
            }
            viewer::Event::Move(p) if p.contact != 0 => Step::Move(p),
            viewer::Event::Button(p, button, false) => Step::Up(p, button),
            viewer::Event::Wheel(p, d, horizontal) if p.contact != 0 => {
                Step::Wheel(p, d, horizontal)
            }
            // An ordinary hover or wheel has no right to overtake an unfinished
            // UP, but preserve its latest state so it flushes once UP finishes
            // and routing returns to Direct.
            viewer::Event::Move(p)
                if !self.mapped_input.steps.is_empty()
                    || matches!(self.pointer_route, PointerRoute::Mapped(_)) =>
            {
                if p.buttons == 0
                    && p.contact == 0
                    && let Some(header) = self.view.video.header()
                    && let Some(point) = p
                        .in_frame(header)
                        .filter(|pt| in_view(*pt, header.size, &header.mapping))
                {
                    self.pending_hover = None;
                    self.pending_focused_move = Some(point);
                }
                return Ok(());
            }
            viewer::Event::Wheel(p, delta, horizontal)
                if !self.mapped_input.steps.is_empty()
                    || matches!(self.pointer_route, PointerRoute::Mapped(_)) =>
            {
                if delta != 0
                    && p.buttons == 0
                    && p.contact == 0
                    && let Some(header) = self.view.video.header()
                    && let Some(point) = p
                        .in_frame(header)
                        .filter(|pt| in_view(*pt, header.size, &header.mapping))
                {
                    self.pending_hover = None;
                    self.pending_focused_move = None;
                    match &mut self.pending_focused_wheel {
                        Some(pending) => pending.add(point, delta, horizontal),
                        slot => *slot = Some(PendingWheel::new(point, delta, horizontal)),
                    }
                }
                return Ok(());
            }
            _ if !self.mapped_input.steps.is_empty()
                || matches!(self.pointer_route, PointerRoute::Mapped(_)) =>
            {
                return Ok(());
            }
            event => return self.ordinary_pointer(event),
        };
        self.queue_mapped_step(step)
    }

    fn queue_mapped_step(&mut self, step: Step) -> Result<()> {
        // Coalesce consecutive in-flight moves (same contact & landing surface)
        // and same-axis wheels while draining backpressure so high-rate
        // touchpads never overflow the bounded gesture queue during Wi-Fi jitter.
        match (&step, self.mapped_input.steps.back_mut()) {
            (Step::Move(next), Some(Step::Move(prev)))
                if prev.contact == next.contact
                    && prev.landing.map(|l| (l.attachment, l.mapping_id))
                        == next.landing.map(|l| (l.attachment, l.mapping_id)) =>
            {
                *prev = *next;
                return self.drain_mapped_input();
            }
            (
                Step::Wheel(next_p, next_delta, next_h),
                Some(Step::Wheel(prev_p, prev_delta, prev_h)),
            ) if *prev_h == *next_h
                && prev_p.contact == next_p.contact
                && prev_p.landing == next_p.landing =>
            {
                if let Some(sum) = prev_delta.checked_add(*next_delta) {
                    *prev_p = *next_p;
                    *prev_delta = sum;
                    return self.drain_mapped_input();
                }
            }
            _ => {}
        }
        if self.mapped_input.steps.len() >= 256 {
            return self.abort_mapped_input("pointer input queue exceeded");
        }
        self.mapped_input.steps.push_back(step);
        self.drain_mapped_input()
    }

    pub(super) fn drain_mapped_input(&mut self) -> Result<()> {
        if let PointerRoute::Mapped(active) = &self.pointer_route
            && (self.core.active_input_attachment() != Some(active.source_point().attachment)
                || self.core.input.epoch() != active.epoch()
                || !self.core.remote_allowed()
                || !self.core.input.focused()
                || self.core.switching.busy())
        {
            return self.abandon_pointer_gesture();
        }
        while !self.mapped_input.steps.is_empty()
            && self.core.pending_count() < 128
            && !self.core.input.has_unsent_keys()
        {
            if matches!(self.mapped_input.steps.front(), Some(Step::Key(_)))
                && !self.core.input.synchronized()
            {
                break;
            }
            let step = self
                .mapped_input
                .next_step(&self.pointer_route, |button| {
                    self.core.input.owns_button(button)
                })
                .expect("queued step");
            if let Err(err) = self.send_mapped_step(step) {
                return self.abort_mapped_input(&err.to_string());
            }
        }
        if self.mapped_input.steps.is_empty() && !self.pointer_route.holds_pointer_focus() {
            self.flush_focused_move()?;
            self.flush_focused_wheel()?;
        }
        Ok(())
    }

    fn abort_mapped_input(&mut self, reason: &str) -> Result<()> {
        self.abandon_pointer_gesture()?;
        self.error(0, "pointer_gesture", reason)
    }

    fn send_mapped_step(&mut self, step: Step) -> Result<()> {
        let (sample, change) = match step {
            Step::AfterKeys {
                attachment,
                epoch,
                input,
            } => {
                ensure!(
                    self.core.active_input_attachment() == Some(attachment)
                        && self.core.input.epoch() == epoch,
                    "pointer input changed while waiting for a drag modifier"
                );
                return self.deliver_physical_input(input);
            }
            Step::Down { sample, button, .. }
                if matches!(self.pointer_route, PointerRoute::Mapped(_)) =>
            {
                (sample, Some((button, true)))
            }
            Step::Down {
                sample,
                frame,
                button,
            } => {
                return self.begin_mapped_press(sample, button, &frame);
            }
            Step::Key(key) => {
                let forwarding = self.core.input.focused()
                    && self.core.remote_allowed()
                    && (matches!(self.pointer_route, PointerRoute::Mapped(_))
                        || self.core.foreground());
                if self.core.input.observe(0, key, forwarding)? {
                    self.core.flush_keys(Instant::now())?;
                }
                return Ok(());
            }
            Step::Wheel(p, delta, horizontal) => {
                // Wheel is an independent source-scoped command. A drag never
                // upgrades it to wheel authority over a second attachment.
                if let Some(over) = p.landing
                    && Some(over.attachment) == self.core.attached().ok()
                {
                    self.check_landing(Some(over))?;
                    self.core.send_input(
                        vec![0],
                        InputCommand::Wheel {
                            epoch: self.core.input.epoch(),
                            mapping_id: over.mapping_id,
                            point: over.point,
                            delta,
                            horizontal,
                        },
                        Instant::now(),
                    )?;
                }
                return Ok(());
            }
            Step::Move(p) => (p, None),
            Step::Up(p, button) => (p, Some((button, false))),
        };
        self.advance_mapped_press(sample, change)
    }

    fn begin_mapped_press(
        &mut self,
        sample: SurfacePoint,
        button: Button,
        frame: &VideoHeader,
    ) -> Result<()> {
        let (Some(origin), Some(over)) = (sample.origin, sample.landing) else {
            return Ok(());
        };
        if sample.contact == 0
            || over.attachment != frame.attachment
            || over.mapping_id != frame.mapping_id
            || sample.in_frame(frame) != Some(over.point)
            || !self.view.video.header().is_some_and(|live| {
                live.attachment == frame.attachment
                    && live.stream_id == frame.stream_id
                    && live.generation == frame.generation
                    && live.size == frame.size
                    && crate::input_state::same_mapping(&live.mapping, &frame.mapping)
            })
        {
            return Ok(());
        }
        self.check_landing(Some(over))?;
        let mut press = match self.view.viewer.observe_mapped_drag(
            sample.contact,
            self.core.input.epoch(),
            button,
            origin,
            over,
            frame,
        ) {
            Some(press) => press,
            None => {
                // No native DOWN request exists. Keep any real forwarded keys
                // owned, but never manufacture a remote button release.
                self.abandon_pointer_gesture()?;
                return self.error(
                    0,
                    "pointer_gesture",
                    "mapped press has no stable source presentation",
                );
            }
        };
        let id = self
            .core
            .start_pointer(frame, over, button, Instant::now())?;
        press.set_epoch(self.core.input.epoch());
        if !press.promote_mapped(id) {
            // The native DOWN request exists. Never leave it without the
            // client owner which owns its continuation and release.
            self.abandon_pointer_gesture()?;
            return self.error(0, "pointer_gesture", "mapped press was already promoted");
        }
        if let Some(binding) = press.binding() {
            self.view
                .viewer
                .arm_feedback(binding, press.feedback_origin());
        }
        self.pointer_route = PointerRoute::Mapped(Box::new(press));
        Ok(())
    }

    fn finish_source_chord(
        &mut self,
        source_id: u64,
        sample: SurfacePoint,
        change: Option<(Button, bool)>,
    ) -> Result<()> {
        // Remaining chord buttons belong to the source lease only. No
        // further motion may be delivered to another mapped destination.
        let source = sample.landing.filter(|p| p.attachment == source_id);
        if let Some(over) = source {
            self.check_landing(Some(over))?;
            let pointer = match change {
                Some((button, down)) => Pointer::Button {
                    point: over.point,
                    button,
                    down,
                },
                None => Pointer::Move(over.point),
            };
            self.core
                .send_pointer(vec![0], over.mapping_id, pointer, Instant::now())?
                .context("source no longer owns the remaining chord")?;
            if !self.core.input.has_pressed_buttons() {
                self.pointer_route = PointerRoute::Direct;
            }
        } else if change.is_some() {
            self.abandon_pointer_gesture()?;
        }
        Ok(())
    }

    fn advance_mapped_press(
        &mut self,
        sample: SurfacePoint,
        change: Option<(Button, bool)>,
    ) -> Result<()> {
        let PointerRoute::Mapped(active) = &self.pointer_route else {
            return Ok(());
        };
        ensure!(
            sample.contact == active.contact(),
            "pointer capture changed"
        );
        if let Some((button, down)) = change {
            ensure!(
                self.core.input.owns_button(button) != down,
                "mouse button state is inconsistent with this press"
            );
        }
        if active.origin_released() {
            return self.finish_source_chord(active.source_point().attachment, sample, change);
        }
        self.check_landing(sample.landing)?;
        let PointerRoute::Mapped(active) = &mut self.pointer_route else {
            unreachable!()
        };
        let screen = sample.screen.context("pointer position unavailable")?;
        let motion = active.mapped_motion(sample.contact, screen, sample.landing);
        if change.is_none() && motion.is_none() {
            return Ok(());
        }
        let point = motion
            .map(|motion| motion.point)
            .or_else(|| active.point_at(screen))
            .context("pointer coordinates unavailable")?;
        let over = sample.landing;
        let pointer = match change {
            Some((button, down)) => Pointer::Button {
                point,
                button,
                down,
            },
            None => Pointer::Move(point),
        };
        let request = self.core.continue_pointer(
            active.source_point().mapping_id,
            pointer,
            PointerGestureSample {
                press: active.down().context("mapped press has no DOWN")?,
                over,
            },
            Instant::now(),
        )?;
        if change == Some((active.button(), false)) {
            if self.core.input.has_pressed_buttons() {
                active.mark_origin_released();
                active.stop_following();
                return Ok(());
            }
            let drop_target = (
                active.source_point().attachment,
                PointerGestureSample {
                    press: active.down().context("mapped press has no DOWN")?,
                    over,
                },
            );
            let PointerRoute::Mapped(mut press) = std::mem::take(&mut self.pointer_route) else {
                unreachable!("mapped press was checked")
            };
            self.pointer_route = if press.release(sample.press, Instant::now()) {
                PointerRoute::Source(press)
            } else {
                PointerRoute::Direct
            };
            self.follow_source_drag();
            self.remember_drop_target(request, drop_target.0, Some(drop_target.1));
            self.sent_caption_up(drop_target.0, request);
        }
        Ok(())
    }
}

fn eligible_landing(frame: &VideoHeader, over: MappedPointerPoint) -> bool {
    frame.attachment == over.attachment
        && frame.mapping.window().is_some()
        && frame.mapping_id >= over.mapping_id
        && in_view(over.point, frame.size, &frame.mapping)
}

fn owns_mapped_pointer(route: &PointerRoute, release_pending: bool) -> bool {
    !release_pending && matches!(route, PointerRoute::Direct | PointerRoute::Mapped(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_pointer_routing_requires_an_unowned_press() {
        let mapped = PointerRoute::Mapped(Box::new(viewer::SourceDrag::test_mapped(
            RequestId::new(9).unwrap(),
            5,
            1,
            crate::drag::PressOrigin {
                screen: [0, 0],
                local: [0, 0],
                image: [0, 0],
                pixels: [100, 100],
                extent: [100, 100],
            },
            MappedPointerPoint {
                attachment: 10,
                mapping_id: 7,
                point: [0, 0],
            },
        )));
        let source = PointerRoute::Source(Box::new(viewer::SourceDrag::test_press()));
        assert!(owns_mapped_pointer(&PointerRoute::Direct, false));
        assert!(owns_mapped_pointer(&mapped, false));
        assert!(!owns_mapped_pointer(&mapped, true));
        assert!(!owns_mapped_pointer(&source, false));
    }

    #[test]
    fn a_newer_mapping_must_still_contain_the_observed_landing_pixel() {
        let frame = crate::test_support::header(7, 1);
        let over = MappedPointerPoint {
            attachment: frame.attachment,
            mapping_id: frame.mapping_id,
            point: [40, 30],
        };
        assert!(eligible_landing(&frame, over));

        let mut newer = frame.clone();
        newer.mapping_id += 1;
        assert!(eligible_landing(&newer, over));

        let mut cropped = newer.clone();
        cropped.size = [20, 20];
        assert!(!eligible_landing(&cropped, over));

        let mut older = frame.clone();
        older.mapping_id -= 1;
        assert!(!eligible_landing(&older, over));

        let mut replaced = frame.clone();
        replaced.attachment += 1;
        assert!(!eligible_landing(&replaced, over));
    }

    #[test]
    fn release_only_displacement_precedes_up_without_retargeting_a_stationary_pointer() {
        let source = MappedPointerPoint {
            attachment: 2,
            mapping_id: 41,
            point: [10, 10],
        };
        let destination = MappedPointerPoint {
            attachment: 3,
            mapping_id: 72,
            point: [80, 7],
        };
        for over in [Some(destination), None] {
            let mut route = PointerRoute::Mapped(Box::new(viewer::SourceDrag::test_mapped(
                RequestId::new(99).unwrap(),
                5,
                1,
                crate::drag::PressOrigin {
                    screen: [-210, 30],
                    local: [10, 10],
                    image: source.point,
                    pixels: [50, 100],
                    extent: [100, 100],
                },
                source,
            )));
            let mut up = SurfacePoint::default();
            up.contact = 5;
            up.screen = Some([-290, 30]);
            up.landing = over;
            let mut queue = MappedInput::default();
            queue.steps.push_back(Step::Up(up, Button::Left));
            let Some(Step::Move(motion)) = queue.next_step(&route, |_| true) else {
                panic!("missing displacement at release");
            };
            assert_eq!((motion.screen, motion.landing), (up.screen, over));
            assert_eq!(queue.steps.len(), 1);
            let PointerRoute::Mapped(active) = &mut route else {
                unreachable!()
            };
            assert!(active.mapped_motion(5, up.screen.unwrap(), over).is_some());
            assert!(
                matches!(queue.next_step(&route, |_| true), Some(Step::Up(p, Button::Left)) if p.landing == over)
            );
            assert!(queue.steps.is_empty());

            // A window can appear under a stationary mouse. Report the true
            // recipient of UP without inventing intervening movement.
            up.landing = Some(source);
            queue.steps.push_back(Step::Up(up, Button::Left));
            assert!(
                matches!(queue.next_step(&route, |_| true), Some(Step::Up(p, Button::Left)) if p.landing == Some(source))
            );
            // One local pixel can cross onto another surface even though its
            // displacement rounds to the same pixel in the source image.
            up.screen = Some([-289, 30]);
            queue.steps.push_back(Step::Up(up, Button::Left));
            assert!(
                matches!(queue.next_step(&route, |_| true), Some(Step::Move(p)) if p.landing == Some(source))
            );
            queue.clear();
            // A stale release is validated and rejected as a release. It
            // cannot create a move after ownership of the button ends.
            up.screen = Some([-300, 28]);
            queue.steps.push_back(Step::Up(up, Button::Left));
            assert!(matches!(
                queue.next_step(&route, |_| false),
                Some(Step::Up(..))
            ));
        }
    }
}
