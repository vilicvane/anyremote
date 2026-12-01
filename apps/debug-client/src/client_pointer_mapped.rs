//! Ordered native input for a Host that accepts press-bound destinations.
//! The origin is fixed at DOWN. Only the landing changes as the cursor moves.
use super::*;
use crate::{drag::PressOrigin, viewer::SurfacePoint};
use anyremote_session::{MappedPointerPoint, PointerGestureSample, RequestId};
use std::collections::VecDeque;

pub(in crate::client) struct HeldPress {
    contact: u64,
    id: RequestId,
    source: MappedPointerPoint,
    origin: PressOrigin,
    epoch: u64,
    button: Button,
    origin_released: bool,
    last: ([i32; 2], Option<MappedPointerPoint>),
    last_screen: [i32; 2],
    pub(super) projection: Option<Box<viewer::SourceDrag>>,
}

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
            && !press.origin_released
            && sample.contact == press.contact
            && owns_button(*button)
            && let Some(screen) = sample.screen
            && screen != press.last_screen
            && let Some(endpoint) = press.origin.point(screen)
            && (endpoint, sample.landing) != press.last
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
            attachment: self.core.attached()?,
            epoch: self.core.input.epoch(),
            input,
        })
    }
    pub(super) fn uses_mapped_input(&self) -> bool {
        self.observer.is_some()
            && self.core.mapped_pointer_gestures
            && self
                .core
                .attachment
                .as_ref()
                .is_some_and(|a| a.target.window_id().is_some())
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
            frame.attachment == over.attachment
                && self.core.accepts_view_frame(frame)
                && frame.mapping.window().is_some()
                && frame.mapping_id >= over.mapping_id,
            "drag destination is no longer an eligible mapping"
        );
        if frame.mapping_id == over.mapping_id {
            ensure!(
                in_view(over.point, frame.size, &frame.mapping),
                "drag destination is outside the mapped pixels"
            );
        }
        Ok(())
    }

    pub(in crate::client) fn native_key(&mut self, key: RawKey) -> Result<()> {
        if self.uses_mapped_input()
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
            // An ordinary hover has no right to overtake an unfinished UP.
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
        if self.mapped_input.steps.len() >= 256 {
            return self.abort_mapped_input("pointer input queue exceeded");
        }
        self.mapped_input.steps.push_back(step);
        self.drain_mapped_input()
    }

    pub(super) fn drain_mapped_input(&mut self) -> Result<()> {
        if let PointerRoute::Mapped(active) = &self.pointer_route
            && (self.core.attached().ok() != Some(active.source.attachment)
                || self.core.input.epoch() != active.epoch
                || !self.core.remote_allowed()
                || !self.core.input.focused()
                || self.core.switching.busy())
        {
            // Epoch changes already run the authoritative input cleanup.
            self.cancel_pointer_gesture();
            return Ok(());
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
        Ok(())
    }

    fn abort_mapped_input(&mut self, reason: &str) -> Result<()> {
        self.cancel_pointer_gesture();
        if self.core.attachment.is_some() && self.core.remote_allowed() {
            self.core.release(Instant::now())?;
        }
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
                    self.core.attached().ok() == Some(attachment)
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
        let id = self
            .core
            .start_pointer(frame, over, button, Instant::now())?;
        let epoch = self.core.input.epoch();
        let projection = if sample.press != 0 && button == Button::Left {
            self.view
                .viewer
                .observe_drag(id, sample.press, epoch, origin, frame)
                .map(Box::new)
        } else {
            None
        };
        self.pointer_route = PointerRoute::Mapped(HeldPress {
            id,
            epoch,
            button,
            origin_released: false,
            contact: sample.contact,
            source: over,
            origin,
            projection,
            last: (over.point, Some(over)),
            last_screen: origin.screen,
        });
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
            let command = self
                .core
                .input
                .pointer(over.mapping_id, pointer)
                .context("source no longer owns the remaining chord")?;
            self.core.send_input(vec![0], command, Instant::now())?;
            if !self.core.input.has_pressed_buttons() {
                self.pointer_route = PointerRoute::Direct;
            }
        } else if change.is_some() {
            self.cancel_pointer_gesture();
            self.core.release(Instant::now())?;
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
        ensure!(sample.contact == active.contact, "pointer capture changed");
        if let Some((button, down)) = change {
            ensure!(
                self.core.input.owns_button(button) != down,
                "mouse button state is inconsistent with this press"
            );
        }
        if active.origin_released {
            return self.finish_source_chord(active.source.attachment, sample, change);
        }
        self.check_landing(sample.landing)?;
        let PointerRoute::Mapped(active) = &mut self.pointer_route else {
            unreachable!()
        };
        let screen = sample.screen.context("pointer position unavailable")?;
        let point = active
            .origin
            .point(screen)
            .context("pointer coordinates unavailable")?;
        let over = sample.landing;
        active.last_screen = screen;
        if change.is_none() && active.last == (point, over) {
            return Ok(());
        }
        active.last = (point, over);
        if let Some(projection) = &mut active.projection {
            projection.moved_to(point);
        }
        let pointer = match change {
            Some((button, down)) => Pointer::Button {
                point,
                button,
                down,
            },
            None => Pointer::Move(point),
        };
        let command = self
            .core
            .input
            .pointer(active.source.mapping_id, pointer)
            .context("source no longer owns pointer button")?;
        let request = self.core.continue_pointer(
            command,
            PointerGestureSample {
                press: active.id,
                over,
            },
            Instant::now(),
        )?;
        if change == Some((active.button, false)) {
            if self.core.input.has_pressed_buttons() {
                active.projection = None;
                active.origin_released = true;
                return Ok(());
            }
            let drop_target = (
                active.source.attachment,
                PointerGestureSample {
                    press: active.id,
                    over,
                },
            );
            self.pointer_route = if let Some(mut press) = active.projection.take()
                && press.release(sample.press, Instant::now())
            {
                PointerRoute::Source {
                    press,
                    follow: true,
                }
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

#[cfg(test)]
mod tests {
    use super::*;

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
            let mut route = PointerRoute::Mapped(HeldPress {
                contact: 5,
                id: RequestId::new(99).unwrap(),
                source,
                origin: PressOrigin {
                    screen: [-210, 30],
                    local: [10, 10],
                    image: source.point,
                    pixels: [50, 100],
                    extent: [100, 100],
                },
                epoch: 1,
                button: Button::Left,
                origin_released: false,
                last: (source.point, Some(source)),
                last_screen: [-210, 30],
                projection: None,
            });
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
            active.last = ([-30, 10], over);
            active.last_screen = up.screen.unwrap();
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
