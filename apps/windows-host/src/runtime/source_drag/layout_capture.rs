use super::*;
use anyremote_windows_control::ScreenPoint;

/// The DOWN request, the layout the peer acknowledged before contact, and
/// at most one successful external MOVE. A withheld MOVE spends its receipt.
pub(super) struct Gesture {
    down: RequestId,
    generation: u64,
    last: Option<Landing>,
    outside: bool,
}

struct Landing {
    attachment: u64,
    point: ScreenPoint,
}

impl Gesture {
    pub(super) fn new(down: RequestId, generation: u64) -> Self {
        Self {
            down,
            generation,
            last: None,
            outside: false,
        }
    }
}

impl Gesture {
    fn accepts(&self, query: Query, epoch: u64, connection: u64, req: &InputRequest) -> bool {
        let Some(sample) = req.gesture else {
            return false;
        };
        query.connection == connection
            && query.attachment == req.attachment
            && self.down == sample.press
            && sample.press < req.id
            && match req.command {
                InputCommand::PointerMove {
                    epoch: incoming,
                    mapping_id,
                    ..
                } => {
                    req.observe_root_drag == Some(query.request)
                        && incoming == epoch
                        && mapping_id >= query.mapping
                }
                InputCommand::Button {
                    epoch: incoming,
                    mapping_id,
                    down: false,
                    button: anyremote_session::Button::Left,
                    ..
                } => {
                    req.observe_root_drag.is_none()
                        && incoming == epoch
                        && mapping_id >= query.mapping
                }
                _ => false,
            }
    }
}

impl Runtime {
    pub(in crate::runtime) fn missing_layout_landing(
        &self,
        connection: u64,
        req: &InputRequest,
    ) -> bool {
        req.gesture.is_none()
            && self.hit_tests.drag.active.as_ref().is_some_and(|press| {
                press.query.connection == connection
                    && press.query.attachment == req.attachment
                    && press.layout.as_ref().is_some_and(|l| l.outside)
                    && matches!(
                        req.command,
                        InputCommand::Button {
                            button: anyremote_session::Button::Left,
                            down: false,
                            ..
                        } | InputCommand::PointerMove { .. }
                    )
            })
    }

    pub(in crate::runtime) fn owns_layout_sample(
        &self,
        connection: u64,
        req: &InputRequest,
    ) -> bool {
        self.hit_tests.drag.active.as_ref().is_some_and(|p| {
            p.layout
                .as_ref()
                .is_some_and(|l| l.accepts(p.query, p.epoch, connection, req))
        })
    }
    pub(in crate::runtime) fn layout_control_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
    ) -> Result<bool> {
        ensure!(
            self.owns_layout_sample(connection, req),
            "source landing press expired"
        );
        let sample = req.gesture.context("missing pointer landing")?;
        // Real root move/size loops retain their dedicated observed geometry
        // route. A content receiver never gains this permission from its layout.
        if self.root_move_capture().is_ok() {
            return Ok(false);
        }
        let press = self.hit_tests.drag.active.as_ref().context("press ended")?;
        let layout = press.layout.as_ref().context("layout offer ended")?;
        let view = self.active.as_ref().context("view ended")?.view.window()?;
        let current = deferred::prewrite_read(|| view.target.snapshot())?;
        ensure!(
            current.id == press.original.id
                && current.foreground
                && current.layout_matches(&press.original)
                && current.position_revision == press.original.position_revision,
            "source placement changed"
        );
        let epoch = press.epoch;
        let moving = matches!(req.command, InputCommand::PointerMove { .. });
        let displaced = if let InputCommand::PointerMove { point, .. } = req.command {
            let client =
                anchored_client_point(press.anchor, point, press.query.point, current.client)?;
            ScreenPoint {
                x: current
                    .client
                    .left
                    .checked_add(client.x)
                    .context("source x overflow")?,
                y: current
                    .client
                    .top
                    .checked_add(client.y)
                    .context("source y overflow")?,
            }
        } else {
            // The ordinary UP retains its legacy command point. Only its
            // semantic landing and the final ordered MOVE determine the endpoint.
            layout.last.as_ref().map_or(
                ScreenPoint {
                    x: press.anchor[0],
                    y: press.anchor[1],
                },
                |l| l.point,
            )
        };
        let destination = sample.over.map(|p| p.attachment);
        if destination == Some(req.attachment) {
            let (_, point) = self
                .layout_pixel(connection, req.attachment, layout.generation, sample.over)?
                .context("source landing is covered")?;
            if moving {
                ensure!(
                    point == displaced,
                    "source landing disagrees with the ordered motion"
                );
            } else if let Some(sent) = &press.submitted {
                ensure!(
                    point == sent.point && !layout.outside,
                    "source release lacks its final move"
                );
            } else {
                ensure!(
                    !layout.outside
                        && point
                            == (ScreenPoint {
                                x: press.anchor[0],
                                y: press.anchor[1]
                            }),
                    "missing source motion"
                );
            }
            let gesture = self
                .hit_tests
                .drag
                .active
                .as_mut()
                .unwrap()
                .layout
                .as_mut()
                .unwrap();
            gesture.last = None;
            gesture.outside = false;
            return Ok(false);
        }
        let point =
            self.layout_pixel(connection, req.attachment, layout.generation, sample.over)?;
        let press = self.hit_tests.drag.active.as_mut().unwrap();
        let layout = press.layout.as_mut().unwrap();
        let last = layout.last.take();
        layout.outside = true;
        let view = self.active.as_mut().unwrap().view.window_mut()?;
        let Some((attachment, (target, point))) = destination.zip(point) else {
            press.submitted = None;
            ensure!(moving, "release is outside the acknowledged layout");
            return Ok(true);
        };
        if moving {
            press.submitted = None;
            if view
                .input
                .try_move_captured_control(epoch, &current, &target, point)?
            {
                press.submitted = Some(Submitted::applied(&current, point));
                layout.last = Some(Landing { attachment, point });
            }
        } else {
            ensure!(
                last.is_some_and(|last| last.attachment == attachment && last.point == point),
                "outside release has no submitted source capture motion"
            );
            ensure!(
                view.input
                    .try_release_captured_control(epoch, &current, &target, point)?,
                "original control no longer captures the release pixel"
            );
            view.drag_visual_press = None;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{MappedPointerPoint, PointerGestureSample};

    #[test]
    fn layout_sample_is_owned_by_one_down_hit_epoch_and_attachment() {
        let id = |v| RequestId::new(v).unwrap();
        let q = Query {
            connection: 1,
            attachment: 2,
            mapping: 20,
            window: 9,
            point: [7, 8],
            request: id(30),
            layout_generation: Some(8),
        };
        let layout = Gesture::new(id(33), 8);
        let command = InputCommand::PointerMove {
            epoch: 4,
            mapping_id: 22,
            point: [400, 12],
        };
        let mut req = InputRequest {
            id: id(35),
            attachment: 2,
            observe_root_drag: Some(id(30)),
            observe_root_resize: false,
            gesture: Some(PointerGestureSample {
                press: id(33),
                over: Some(MappedPointerPoint {
                    attachment: 3,
                    mapping_id: 1200,
                    point: [13, 14],
                }),
            }),
            command,
        };
        assert!(layout.accepts(q, 4, 1, &req));
        assert!(!layout.accepts(q, 5, 1, &req));
        assert!(!layout.accepts(q, 4, 2, &req));
        req.gesture.as_mut().unwrap().over = None;
        assert!(layout.accepts(q, 4, 1, &req));
        req.attachment = 3;
        assert!(!layout.accepts(q, 4, 1, &req));
        req.attachment = 2;
        req.observe_root_drag = Some(id(29));
        assert!(!layout.accepts(q, 4, 1, &req));
        req.observe_root_drag = None;
        req.command = InputCommand::Button {
            epoch: 4,
            mapping_id: 22,
            point: [8, 8],
            button: anyremote_session::Button::Left,
            down: false,
        };
        assert!(layout.accepts(q, 4, 1, &req));
        req.gesture.as_mut().unwrap().press = id(32);
        assert!(!layout.accepts(q, 4, 1, &req));
    }
}
