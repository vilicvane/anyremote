use super::*;
use anyremote_windows_control::{DragWorkspace, ScreenPoint};

/// The layout the peer acknowledged before contact and the workspace grant
/// bound to that contact. Gesture ownership stays in `GestureIdentity`;
/// native deliveries are owned by the press ledger.
pub(super) struct LandingGrant {
    generation: Option<u64>,
    pub(super) workspace: Option<DragWorkspace>,
}

// Ordinary captured controls handle their own button sequence. Only the
// out-of-process drag broker needs to hand a new destination its final hover.
// This check affects scheduling. try_input revalidates actual capture for UP.
fn source_owns_capture(source: &WindowSnapshot) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsChild;
    let Ok(info) = gui_thread_info(source.thread_id) else {
        return false;
    };
    // SAFETY: compare capture HWND relationship against the source window.
    unsafe { info.hwndCapture == source.hwnd || IsChild(source.hwnd, info.hwndCapture).as_bool() }
}

fn prewrite_landing_error(
    error: anyhow::Error,
    baseline: &WindowSnapshot,
    target: &TrackedWindow,
) -> anyhow::Error {
    let error = deferred::prewrite_error(error);
    if deferred::is_deferred(&error) {
        return error;
    }
    // If the source root moved, lost foreground (e.g. spawned a sibling), or
    // hid (e.g. merged its single tab into another window) during the prewrite
    // landing read, defer to the next observation instead of treating the race
    // as stale client geometry.
    match target.snapshot() {
        Err(anyremote_windows_control::Error::StateChanged) => deferred::awaiting_observation(),
        Ok(live)
            if !live.visible
                || !live.foreground
                || !crate::window_stream::same_landing(baseline, &live) =>
        {
            deferred::awaiting_observation()
        }
        _ => error,
    }
}

fn current_physical_cursor() -> Option<ScreenPoint> {
    let _dpi = native::PhysicalPixels::new().ok()?;
    let mut pt = POINT::default();
    // SAFETY: read-only query of the physical cursor coordinate.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt).ok()? };
    Some(ScreenPoint { x: pt.x, y: pt.y })
}

impl LandingGrant {
    pub(super) fn new(generation: Option<u64>, workspace: Option<DragWorkspace>) -> Self {
        Self {
            generation,
            workspace,
        }
    }

    fn accepts(&self, identity: GestureIdentity, connection: u64, req: &InputRequest) -> bool {
        let Some(sample) = req.gesture else {
            return false;
        };
        identity.connection() == connection
            && identity.attachment() == req.attachment
            && identity.down() == sample.press
            && sample.press < req.id
            && match req.command {
                InputCommand::PointerMove {
                    epoch: incoming,
                    mapping_id,
                    ..
                } => {
                    req.observe_root_drag == Some(identity.hit())
                        && incoming == identity.epoch()
                        && mapping_id >= identity.mapping_floor()
                }
                InputCommand::Button {
                    epoch: incoming,
                    mapping_id,
                    down: false,
                    button: anyremote_session::Button::Left,
                    ..
                } => {
                    req.observe_root_drag.is_none()
                        && incoming == identity.epoch()
                        && mapping_id >= identity.mapping_floor()
                }
                _ => false,
            }
    }
}

impl Runtime {
    pub(super) fn dispatch_deadline(&self, request: &InputRequest) -> Option<Instant> {
        let press = self.hit_tests.drag.active.as_ref()?;
        press.delivery.dispatch_for(request, press.identity.down())
    }

    pub(super) fn take_dispatch_wake(&mut self, request: &InputRequest, now: Instant) -> bool {
        let Some(press) = self.hit_tests.drag.active.as_mut() else {
            return false;
        };
        press
            .delivery
            .take_dispatch_wake(request, press.identity.down(), now)
    }

    pub(in crate::runtime) fn missing_layout_landing(
        &self,
        connection: u64,
        req: &InputRequest,
    ) -> bool {
        req.gesture.is_none()
            && self.hit_tests.drag.active.as_ref().is_some_and(|press| {
                press.identity.connection() == connection
                    && press.identity.attachment() == req.attachment
                    && press.layout.is_some()
                    && press.delivery.outside(req.attachment)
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
                .is_some_and(|l| l.accepts(p.identity, connection, req))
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
        let press = self.hit_tests.drag.active.as_ref().context("press ended")?;
        let layout = press.layout.as_ref().context("layout offer ended")?;
        if layout.workspace.is_some() {
            ensure!(
                self.ordinary_desktop_ready()
                    && self.display_fault.is_none()
                    && !self.display_targets.is_empty(),
                "workspace grant expired"
            );
        }
        let original_id = press.original.id;
        let original_position_revision = press.original.position_revision;
        let original_snapshot = press.original.clone();
        let is_retained = self.retained_drag.as_ref().is_some_and(|r| {
            r.connection_id == connection && r.origin_attachment == req.attachment
        });
        let current = if is_retained {
            original_snapshot.clone()
        } else {
            let view = self.active.as_ref().context("view ended")?.view.window()?;
            match deferred::prewrite_read(|| view.target.snapshot()) {
                Ok(snapshot) => snapshot,
                Err(error)
                    if matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(
                            anyremote_windows_control::Error::Closed
                                | anyremote_windows_control::Error::StaleTarget
                        )
                    ) =>
                {
                    original_snapshot.clone()
                }
                Err(error) => return Err(error),
            }
        };
        if let Some(handled) = self.try_thread_drag_input(connection, req, &current)? {
            return Ok(handled);
        }
        ensure!(!is_retained, "retained drag lost same-thread sibling owner");
        // Real root resize loops retain their dedicated observed geometry
        // route. A content receiver never gains this permission from its layout.
        if self.root_move_capture().is_ok() {
            return Ok(false);
        }
        if !(current.id == original_id
            && current.foreground
            && current.layout_matches(&original_snapshot)
            && current.position_revision == original_position_revision)
        {
            let src_gui = gui_thread_info(current.thread_id).ok();
            let fg_gui = gui_thread_info(0).ok();
            // SAFETY: read-only diagnostic foreground query on error path only.
            let fg_hwnd = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "source_placement_changed",
                    "request_id": req.id,
                    "orig_max": original_snapshot.maximized,
                    "cur_max": current.maximized,
                    "orig_pos": original_position_revision,
                    "cur_pos": current.position_revision,
                    "orig_layout": original_snapshot.layout_revision,
                    "cur_layout": current.layout_revision,
                    "orig_win": [original_snapshot.window.left, original_snapshot.window.top, original_snapshot.window.right, original_snapshot.window.bottom],
                    "cur_win": [current.window.left, current.window.top, current.window.right, current.window.bottom],
                    "cur_fg": current.foreground,
                    "cur_vis": current.visible,
                    "src_hwnd": current.hwnd.0 as usize,
                    "fg_hwnd": fg_hwnd.0 as usize,
                    "src_flags": src_gui.map(|g| g.flags.0),
                    "src_movesize": src_gui.map(|g| g.hwndMoveSize.0 as usize),
                    "src_cap": src_gui.map(|g| g.hwndCapture.0 as usize),
                    "fg_cap": fg_gui.map(|g| g.hwndCapture.0 as usize),
                })
            );
            anyhow::bail!("source placement changed");
        }
        let press = self.hit_tests.drag.active.as_ref().context("press ended")?;
        let layout = press.layout.as_ref().context("layout offer ended")?;
        let epoch = press.identity.epoch();
        let moving = matches!(req.command, InputCommand::PointerMove { .. });
        let displaced = if let InputCommand::PointerMove { point, .. } = req.command {
            let client =
                anchored_client_point(press.anchor, point, press.identity.point(), current.client)?;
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
            press.delivery.mapped_point().unwrap_or(ScreenPoint {
                x: press.anchor[0],
                y: press.anchor[1],
            })
        };
        let destination = sample.over.map(|p| p.attachment);
        let returned_from_thread_drag =
            destination == Some(req.attachment) && press.delivery.is_thread_drag();
        if let Some(workspace) = &layout.workspace
            && (destination != Some(req.attachment)
                || press.delivery.outside(req.attachment)
                || press.delivery.workspace_motion().is_some()
                || moving
                    && workspace
                        .reachable_point(displaced)
                        .map_err(|err| deferred::prewrite_error(err.into()))?
                        != displaced)
        {
            return self.workspace_control_input(connection, req, &current);
        }
        if destination == Some(req.attachment) {
            if returned_from_thread_drag {
                // The dragged sibling window was re-docked back into the source
                // root, restoring source foreground. Hand control cleanly back
                // to the source route for subsequent motion or release.
                let state = &mut self.hit_tests.drag;
                state.shield.hide();
                state.active.as_mut().unwrap().delivery.return_to_source();
                return Ok(false);
            }
            let source_target = self
                .active
                .as_ref()
                .context("view ended")?
                .view
                .window()?
                .target
                .clone();
            let (_, point) = self
                .layout_pixel(connection, req.attachment, layout.generation, sample.over)
                .map_err(|err| prewrite_landing_error(err, &current, &source_target))?
                .context("source landing is covered")?;
            if moving {
                ensure!(
                    point == displaced,
                    "source landing disagrees with the ordered motion"
                );
            } else if let Some(sent) = press.delivery.source() {
                ensure!(
                    point == sent.point && !press.delivery.outside(req.attachment),
                    "source release lacks its final move"
                );
            } else {
                ensure!(
                    !press.delivery.outside(req.attachment)
                        && point
                            == (ScreenPoint {
                                x: press.anchor[0],
                                y: press.anchor[1]
                            }),
                    "missing source motion"
                );
            }
            let state = &mut self.hit_tests.drag;
            state.shield.hide();
            state.active.as_mut().unwrap().delivery.return_to_source();
            return Ok(false);
        }
        let source_target = self
            .active
            .as_ref()
            .context("view ended")?
            .view
            .window()?
            .target
            .clone();
        let point = self
            .layout_pixel(connection, req.attachment, layout.generation, sample.over)
            .map_err(|err| prewrite_landing_error(err, &current, &source_target))?;
        let press = self.hit_tests.drag.active.as_mut().unwrap();
        let last = press.delivery.take_mapped();
        let view = self.active.as_mut().unwrap().view.window_mut()?;
        let Some((attachment, (target, point))) = destination.zip(point) else {
            press.delivery.clear();
            ensure!(moving, "release is outside the acknowledged layout");
            return Ok(true);
        };
        if moving {
            press.delivery.clear();
            if view
                .input
                .try_move_captured_control(epoch, &current, &target, point)?
            {
                press
                    .delivery
                    .record_mapped(MappedLanding { attachment, point });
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
        let epoch = press.identity.epoch();
        let anchor = press.anchor;
        let down = press.identity.point();
        let source_target = self
            .active
            .as_ref()
            .context("view ended")?
            .view
            .window()?
            .target
            .clone();
        let target = self
            .layout_destination(connection, req.attachment, generation, sample.over)
            .map_err(|err| prewrite_landing_error(err, current, &source_target))?;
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
            .reachable_point(target.as_ref().map_or(requested, |(_, p)| *p))
            .map_err(|err| deferred::prewrite_error(err.into()))?;
        let captured = self
            .active
            .as_ref()
            .and_then(|active| active.view.window().ok())
            .is_some_and(|view| view.input.has_active_drag_capture(current));
        let cursor = current_physical_cursor();
        let shield_landing = if let Some((root, _)) = &target {
            self.hit_tests.drag.shield.prepare_mapped(cursor, point);
            if moving && captured {
                self.reveal_workspace_member(connection, req.attachment, generation, root, point)
                    .map_err(deferred::prewrite_error)?;
            }
            None
        } else if captured {
            Some(
                self.hit_tests
                    .drag
                    .shield
                    .prepare_blank(&self.tracker, cursor, point)
                    .map_err(deferred::prewrite_error)?,
            )
        } else {
            self.hit_tests.drag.shield.hide();
            None
        };
        let mapped_family = self.mapped_family_ids(connection);
        let workspace_drag = self.workspace_drag;
        let super::State {
            active: active_press,
            shield,
            ..
        } = &mut self.hit_tests.drag;
        let press = active_press.as_mut().unwrap();
        let workspace = press.layout.as_ref().unwrap().workspace.as_ref().unwrap();
        let down = press.identity.down();
        let motion = WorkspaceMotion {
            signed,
            attachment: destination,
            point,
        };
        let input = &mut self.active.as_mut().unwrap().view.window_mut()?.input;
        use anyremote_windows_control::WorkspaceDragInput;
        let shield_ids = shield.tracked_ids();
        let permits = |w: &TrackedWindow| {
            shield_ids.contains(&Some(w.id()))
                || mapped_family.contains(&w.id())
                || (workspace_drag
                    && native::desktop_windows::permits_drag_landing(w).unwrap_or(false))
        };
        let mapped = target
            .as_ref()
            .map(|(root, _)| root)
            .or(shield_landing.as_ref());
        if moving {
            press.delivery.clear();
            let applied = match workspace.try_input(
                input,
                epoch,
                current,
                WorkspaceDragInput::Move(point),
                mapped,
                permits,
            ) {
                Ok(applied) => applied,
                Err(error) => {
                    shield.hide();
                    return Err(error.into());
                }
            };
            if applied {
                if target.is_some() {
                    shield.hide();
                } else {
                    shield.finish_blank_move(point);
                }
                press
                    .delivery
                    .record_workspace(req.attachment, motion, Instant::now());
                return Ok(true);
            }
        } else if press.delivery.workspace_motion().is_some() || press.delivery.is_thread_drag() {
            if press.delivery.workspace_motion().is_some()
                && let Err(error) = press.delivery.check_workspace_release(
                    req,
                    down,
                    &motion,
                    Instant::now(),
                    || source_owns_capture(current),
                )
            {
                if !super::deferred::is_deferred(&error) {
                    shield.hide();
                }
                return Err(error);
            }
            let applied = match workspace.try_input(
                input,
                epoch,
                current,
                WorkspaceDragInput::Release(point),
                mapped,
                permits,
            ) {
                Ok(applied) => applied,
                Err(error) => {
                    shield.hide();
                    return Err(error.into());
                }
            };
            if applied {
                if target.is_some() {
                    shield.hide();
                } else {
                    shield.retire_after_release(point);
                }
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
        if destination != Some(req.attachment)
            || press.delivery.outside(req.attachment)
            || requested != point
        {
            return Err(deferred::awaiting_observation());
        }
        // Plain in-window clicks and the first MOVE can precede capture.
        // Use the existing source route until there is an observed handoff.
        press.delivery.return_to_source();
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{MappedPointerPoint, PointerGestureSample};
    use anyremote_windows_control::WindowTracker;
    use windows::core::w;

    #[test]
    fn layout_sample_is_owned_by_one_down_hit_epoch_and_attachment() {
        crate::runtime::cleanup::tests::native_test_desktop::run(|| {
            // SAFETY: a hidden HWND owned by this private test thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("layout landing fixture"),
                    WS_OVERLAPPEDWINDOW,
                    40,
                    40,
                    320,
                    180,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let target = WindowTracker::new().unwrap().track(hwnd).unwrap();
            let id = |v| RequestId::new(v).unwrap();
            let identity = GestureIdentity::new(
                Query {
                    connection: 1,
                    attachment: 2,
                    mapping: 20,
                    window: target.id().value(),
                    point: [7, 8],
                    request: id(30),
                    presented_landings: false,
                    layout_generation: Some(8),
                    scene: 0,
                },
                id(33),
                target.id(),
                5,
                4,
                0,
                0,
                0,
                Some(8),
            );
            let layout = LandingGrant::new(Some(8), None);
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
                command: InputCommand::PointerMove {
                    epoch: 4,
                    mapping_id: 22,
                    point: [400, 12],
                },
            };
            assert!(layout.accepts(identity, 1, &req));
            let mut changed = identity;
            changed.epoch = 5;
            assert!(!layout.accepts(changed, 1, &req));
            changed = identity;
            changed.connection = 2;
            assert!(!layout.accepts(changed, 1, &req));
            req.gesture.as_mut().unwrap().over = None;
            assert!(layout.accepts(identity, 1, &req));
            req.attachment = 3;
            assert!(!layout.accepts(identity, 1, &req));
            req.attachment = 2;
            req.observe_root_drag = Some(id(29));
            assert!(!layout.accepts(identity, 1, &req));
            req.observe_root_drag = None;
            req.command = InputCommand::Button {
                epoch: 4,
                mapping_id: 22,
                point: [8, 8],
                button: anyremote_session::Button::Left,
                down: false,
            };
            assert!(layout.accepts(identity, 1, &req));
            req.gesture.as_mut().unwrap().press = id(32);
            assert!(!layout.accepts(identity, 1, &req));
            // SAFETY: destroy only the HWND created by this test.
            unsafe { DestroyWindow(hwnd).unwrap() };
        });
    }
}
