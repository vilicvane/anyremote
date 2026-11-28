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
}

impl Client {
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
        // Visual placement consumes the physical sample before network credit
        // is considered. Forward the same unmodified event to the source.
        if let PointerRoute::Mapped(active) = &mut self.pointer_route
            && let Some(projection) = &mut active.projection
            && projection.projects_caption()
        {
            let keep = match &event {
                viewer::Event::Move(sample) => self
                    .view
                    .viewer
                    .project_caption_sample(projection, *sample, false),
                viewer::Event::Button(sample, Button::Left, false) => self
                    .view
                    .viewer
                    .project_caption_sample(projection, *sample, true),
                viewer::Event::Button(..) => false,
                _ => true,
            };
            if !keep {
                self.view.viewer.finish_caption_projection();
                active.projection = None;
            }
        }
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
            let step = self.mapped_input.steps.pop_front().expect("queued step");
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
        let point = sample
            .screen
            .and_then(|p| active.origin.point(p))
            .context("pointer coordinates unavailable")?;
        let over = sample.landing;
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
        self.core.continue_pointer(
            command,
            PointerGestureSample {
                press: active.id,
                over,
            },
            Instant::now(),
        )?;
        if change == Some((active.button, false)) {
            if active
                .projection
                .as_ref()
                .is_some_and(|p| p.projects_caption())
            {
                self.view.viewer.finish_caption_projection();
            }
            if self.core.input.has_pressed_buttons() {
                active.projection = None;
                active.origin_released = true;
                return Ok(());
            }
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
        }
        Ok(())
    }
}
