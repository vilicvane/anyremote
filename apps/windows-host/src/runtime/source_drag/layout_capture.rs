use super::*;
use anyremote_windows_control::{DragWorkspace, ScreenPoint};

// An immediate UP in the same burst as the MOVE can reach the system
// broker before the new root handles DragOver. A stationary 80 ms on the
// paired 200%-DPI displays allowed the identical drop to complete. Bound
// this final dispatch interval without blocking input, media, or cancellation.
const DROP_DISPATCH_INTERVAL: Duration = Duration::from_millis(100);

/// The DOWN request, the layout the peer acknowledged before contact, and
/// at most one successful external MOVE. A withheld MOVE spends its receipt.
pub(super) struct Gesture {
    down: RequestId,
    generation: Option<u64>,
    last: Option<Landing>,
    outside: bool,
    workspace: Option<DragWorkspace>,
    workspace_motion: Option<WorkspaceMotion>,
    // SendInput can move the cursor before the destination application has
    // dispatched its DragEnter/DragOver. This is a one-shot deadline for UP,
    // scoped to the last changed pixel of a different mapped root.
    destination_dispatch: Option<Instant>,
}

#[derive(PartialEq, Eq)]
struct WorkspaceMotion {
    signed: [i32; 2],
    attachment: Option<u64>,
    point: ScreenPoint,
}

struct Landing {
    attachment: u64,
    point: ScreenPoint,
}

// Ordinary captured controls handle their own button sequence. Only the
// out-of-process drag broker needs to hand a new destination its final hover.
// This check affects scheduling. try_input revalidates actual capture for UP.
fn source_owns_capture(source: &WindowSnapshot) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsChild;
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read the source queue and compare window relationships.
    unsafe {
        GetGUIThreadInfo(source.thread_id, &mut info).is_ok()
            && (info.hwndCapture == source.hwnd || IsChild(source.hwnd, info.hwndCapture).as_bool())
    }
}

impl Gesture {
    fn record_workspace_motion(&mut self, source: u64, motion: WorkspaceMotion, now: Instant) {
        let destination = motion.attachment;
        if self
            .workspace_motion
            .as_ref()
            .is_none_or(|last| last.attachment != destination || last.point != motion.point)
        {
            self.destination_dispatch = destination
                .filter(|id| *id != source)
                .map(|_| now + DROP_DISPATCH_INTERVAL);
        }
        self.outside = destination != Some(source);
        self.workspace_motion = Some(motion);
    }

    fn check_workspace_release(
        &self,
        request: &InputRequest,
        release: &WorkspaceMotion,
        now: Instant,
        source_capture: impl FnOnce() -> bool,
    ) -> Result<()> {
        ensure!(
            self.workspace_motion.as_ref() == Some(release),
            "workspace release differs from the last ordered movement"
        );
        if self.dispatch_for(request).is_some_and(|at| now < at) && !source_capture() {
            return Err(deferred::awaiting_drop_target());
        }
        Ok(())
    }

    fn dispatch_for(&self, request: &InputRequest) -> Option<Instant> {
        let sample = request.gesture?;
        let target = sample.over?.attachment;
        if !matches!(
            request.command,
            InputCommand::Button {
                button: anyremote_session::Button::Left,
                down: false,
                ..
            }
        ) || sample.press != self.down
            || target == request.attachment
            || self.workspace_motion.as_ref()?.attachment != Some(target)
        {
            return None;
        }
        self.destination_dispatch
    }

    pub(super) fn new(
        down: RequestId,
        generation: Option<u64>,
        workspace: Option<DragWorkspace>,
    ) -> Self {
        Self {
            down,
            generation,
            last: None,
            outside: false,
            workspace,
            workspace_motion: None,
            destination_dispatch: None,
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
    pub(super) fn dispatch_deadline(&self, request: &InputRequest) -> Option<Instant> {
        self.hit_tests
            .drag
            .active
            .as_ref()?
            .layout
            .as_ref()?
            .dispatch_for(request)
    }

    pub(super) fn take_dispatch_wake(&mut self, request: &InputRequest, now: Instant) -> bool {
        let Some(layout) = self
            .hit_tests
            .drag
            .active
            .as_mut()
            .and_then(|p| p.layout.as_mut())
        else {
            return false;
        };
        if layout
            .dispatch_for(request)
            .is_some_and(|deadline| now >= deadline)
        {
            layout.destination_dispatch = None;
            return true;
        }
        false
    }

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
        if layout.workspace.is_some() {
            ensure!(
                self.workspace_drag
                    && self.desktop_catalog_revision().is_some()
                    && self.display_fault.is_none(),
                "workspace grant expired"
            );
        }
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
        if let Some(workspace) = &layout.workspace
            && (destination != Some(req.attachment)
                || layout.outside
                || layout.workspace_motion.is_some()
                || moving && workspace.reachable_point(displaced)? != displaced)
        {
            return self.workspace_control_input(connection, req, &current);
        }
        if destination == Some(req.attachment) {
            let (_, point) = self
                .layout_pixel(connection, req.attachment, layout.generation, sample.over)
                .map_err(deferred::prewrite_error)?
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
        let point = self
            .layout_pixel(connection, req.attachment, layout.generation, sample.over)
            .map_err(deferred::prewrite_error)?;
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
    fn workspace_control_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
        current: &WindowSnapshot,
    ) -> Result<bool> {
        let press = self
            .hit_tests
            .drag
            .active
            .as_ref()
            .context("workspace press ended")?;
        let layout = press.layout.as_ref().context("workspace layout expired")?;
        let generation = layout.generation;
        let sample = req.gesture.context("missing workspace landing")?;
        let destination = sample.over.map(|p| p.attachment);
        let moving = matches!(req.command, InputCommand::PointerMove { .. });
        let epoch = press.epoch;
        let anchor = press.anchor;
        let down = press.query.point;
        let target = self
            .layout_destination(connection, req.attachment, generation, sample.over)
            .map_err(deferred::prewrite_error)?;
        let signed = match req.command {
            InputCommand::PointerMove { point, .. } | InputCommand::Button { point, .. } => point,
            _ => unreachable!(),
        };
        let requested = ScreenPoint {
            x: i32::try_from(i64::from(anchor[0]) + i64::from(signed[0]) - i64::from(down[0]))?,
            y: i32::try_from(i64::from(anchor[1]) + i64::from(signed[1]) - i64::from(down[1]))?,
        };
        let point = layout
            .workspace
            .as_ref()
            .unwrap()
            .reachable_point(target.as_ref().map_or(requested, |(_, p)| *p))?;
        if moving
            && (layout.workspace_motion.is_some() || press.submitted.is_some())
            && let Some((root, _)) = &target
        {
            self.reveal_workspace_member(connection, req.attachment, generation, root, point)?;
        }
        let press = self.hit_tests.drag.active.as_mut().unwrap();
        let layout = press.layout.as_mut().unwrap();
        let workspace = layout.workspace.as_ref().unwrap();
        let motion = WorkspaceMotion {
            signed,
            attachment: destination,
            point,
        };
        let input = &mut self.active.as_mut().unwrap().view.window_mut()?.input;
        use anyremote_windows_control::WorkspaceDragInput;
        let permits =
            |w: &TrackedWindow| native::desktop_windows::permits_drag_landing(w).unwrap_or(false);
        let mapped = target.as_ref().map(|(root, _)| root);
        if moving {
            if workspace.try_input(
                input,
                epoch,
                current,
                WorkspaceDragInput::Move(point),
                mapped,
                permits,
            )? {
                press.submitted = Some(Submitted::applied(current, point));
                layout.record_workspace_motion(req.attachment, motion, Instant::now());
                return Ok(true);
            }
        } else if layout.workspace_motion.is_some() {
            layout.check_workspace_release(req, &motion, Instant::now(), || {
                source_owns_capture(current)
            })?;
            if workspace.try_input(
                input,
                epoch,
                current,
                WorkspaceDragInput::Release(point),
                mapped,
                permits,
            )? {
                self.active
                    .as_mut()
                    .unwrap()
                    .view
                    .window_mut()?
                    .drag_visual_press = None;
                crate::diagnostic!(
                    "{}",
                    serde_json::json!({"event":"workspace_release","request_id":req.id,"source":req.attachment,"target":destination,"target_mapping":sample.over.map(|p| p.mapping_id),"relative_endpoint":[requested.x,requested.y],"requested":target.as_ref().map_or([requested.x,requested.y], |(_, p)| [p.x,p.y]),"landed":[point.x,point.y]})
                );
                return Ok(true);
            }
        }
        if destination != Some(req.attachment) || layout.outside || requested != point {
            return Err(deferred::awaiting_observation());
        }
        // Plain in-window clicks and the first MOVE can precede capture.
        // Use the existing source route until there is an observed handoff.
        layout.workspace_motion = None;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{MappedPointerPoint, PointerGestureSample};

    #[test]
    fn immediate_up_after_crossing_a_gap_waits_for_the_final_target_pixel() {
        let start = Instant::now();
        let press = RequestId::new(8).unwrap();
        let mut layout = Gesture::new(press, Some(7), None);
        let source = 2;
        let target = 1;
        let target_pixel = ScreenPoint { x: 1105, y: 154 };
        let signed = [4945, 154];
        let landing = |attachment, point| WorkspaceMotion {
            signed,
            attachment,
            point,
        };
        let req = InputRequest {
            id: RequestId::new(1480).unwrap(),
            attachment: source,
            observe_root_drag: None,
            observe_root_resize: false,
            gesture: Some(PointerGestureSample {
                press,
                over: Some(MappedPointerPoint {
                    attachment: target,
                    mapping_id: 55,
                    point: [200, 30],
                }),
            }),
            command: InputCommand::Button {
                epoch: 3,
                mapping_id: 12,
                point: signed,
                button: anyremote_session::Button::Left,
                down: false,
            },
        };
        layout.record_workspace_motion(
            source,
            landing(None, ScreenPoint { x: 4945, y: 154 }),
            start,
        );
        layout.record_workspace_motion(source, landing(Some(target), target_pixel), start);
        let final_point = || landing(Some(target), target_pixel);
        assert!(
            layout
                .check_workspace_release(&req, &final_point(), start, || false)
                .is_err()
        );
        assert!(
            layout
                .check_workspace_release(&req, &final_point(), start, || true)
                .is_ok()
        );

        // A duplicate final MOVE must not restart the timer. The native
        // landing still has to match after the delay has elapsed.
        let deadline = layout.dispatch_for(&req).unwrap();
        assert!(deadline > start);
        layout.record_workspace_motion(source, final_point(), deadline - Duration::from_nanos(1));
        assert_eq!(layout.dispatch_for(&req), Some(deadline));
        assert!(
            layout
                .check_workspace_release(&req, &final_point(), deadline, || false)
                .is_ok()
        );
        let different = landing(Some(target), ScreenPoint { x: 1105, y: 155 });
        assert!(
            layout
                .check_workspace_release(&req, &different, deadline, || false)
                .is_err()
        );

        // The same physical pixel can belong to another overlapping mapping.
        layout.record_workspace_motion(source, landing(Some(3), target_pixel), deadline);
        assert!(
            layout
                .check_workspace_release(&req, &final_point(), deadline, || false)
                .is_err()
        );
    }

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
            presented_landings: false,
            layout_generation: Some(8),
        };
        let layout = Gesture::new(id(33), Some(8), None);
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

    #[test]
    fn dispatch_wake_follows_only_the_submitted_cross_window_release() {
        let down = RequestId::new(8).unwrap();
        let at = Instant::now() + DROP_DISPATCH_INTERVAL;
        let mut layout = Gesture::new(down, Some(7), None);
        layout.workspace_motion = Some(WorkspaceMotion {
            signed: [660, 20],
            attachment: Some(2),
            point: ScreenPoint { x: 220, y: 80 },
        });
        layout.destination_dispatch = Some(at);
        let mut req = InputRequest {
            id: RequestId::new(11).unwrap(),
            attachment: 1,
            gesture: Some(PointerGestureSample {
                press: down,
                over: Some(MappedPointerPoint {
                    attachment: 2,
                    mapping_id: 13,
                    point: [28, 20],
                }),
            }),
            observe_root_drag: None,
            observe_root_resize: false,
            command: InputCommand::Button {
                epoch: 3,
                mapping_id: 12,
                point: [660, 20],
                button: anyremote_session::Button::Left,
                down: false,
            },
        };
        assert_eq!(layout.dispatch_for(&req), Some(at));
        req.gesture
            .as_mut()
            .unwrap()
            .over
            .as_mut()
            .unwrap()
            .attachment = 1;
        assert_eq!(layout.dispatch_for(&req), None);
        req.gesture.as_mut().unwrap().over = None;
        assert_eq!(layout.dispatch_for(&req), None);
    }
}
