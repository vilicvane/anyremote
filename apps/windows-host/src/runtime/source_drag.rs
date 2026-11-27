//! Only report what the remote root actually did. A client-area press and
//! all of its input remain owned by the target APP, including a tab tear-out.
use super::*;
use anyremote_session::media::ViewMapping;
use anyremote_windows_control::WindowSnapshot;
use windows::Win32::UI::WindowsAndMessaging::{GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo};
#[path = "source_resize.rs"]
mod resize;
use resize::Motion;
#[path = "source_drag/deferred.rs"]
mod deferred;
#[cfg(test)]
#[path = "source_resize_tests.rs"]
mod tests;

fn native_loop(target: &TrackedWindow, snapshot: &WindowSnapshot) -> Option<GUITHREADINFO> {
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the retained target supplies the thread identity. Only the caller's
    // initialized structure is written; no message enters the source process.
    (unsafe { GetGUIThreadInfo(snapshot.thread_id, &mut gui) }.is_ok()
        && gui.flags.contains(GUI_INMOVESIZE)
        && gui.hwndMoveSize == target.hwnd()
        && target.validate().is_ok())
    .then_some(gui)
}

struct Press {
    query: Query,
    original: WindowSnapshot,
    anchor: [i32; 2],
    epoch: u64,
    observe_resize: bool,
    motion: Motion,
}

impl Press {
    fn observed(&self, view: &WindowView, current: &WindowSnapshot) -> Option<Motion> {
        let keys = view.input.keyboard_state();
        if !keys.synchronized
            || keys.epoch != self.epoch
            || !view.input.owns_button(anyremote_input::Button::Left)
        {
            return None;
        }
        native_loop(&view.target, current)?;
        self.motion
            .observe(&self.original, current, self.observe_resize)
    }
}

struct Released {
    query: Query,
    epoch: u64,
    measured: WindowSnapshot,
    at: Instant,
}

impl Released {
    /// A location event can arrive after UP. The capture must still reproduce
    /// the measured lifetime, every edge and both geometry revisions. Expire
    /// passively so a much later frame cannot complete an old local gesture.
    fn matches(&self, current: &WindowSnapshot, now: Instant) -> bool {
        now.saturating_duration_since(self.at) <= Duration::from_secs(1)
            && self.measured.layout_matches(current)
            && self.measured.position_revision == current.position_revision
            && self.measured.window == current.window
            && self.measured.owner == current.owner
            && current.foreground
            && current.visible
            && current.enabled
            && !current.minimized
            && !current.maximized
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) offered: Option<(Query, WindowSnapshot, [i32; 2])>,
    active: Option<Press>,
    released: Option<Released>,
    pending: Option<deferred::Pending>,
}

impl State {
    pub(super) fn clear_released(&mut self) {
        self.released = None;
    }
}

impl Runtime {
    /// The native UP is independent of video delivery. Save at most one
    /// measured resize still owned by the pressed root just before release.
    pub(in crate::runtime) fn measure_released_resize(
        &mut self,
        connection: u64,
        req: &InputRequest,
    ) {
        self.hit_tests.drag.released = None;
        let InputCommand::Button {
            down: false,
            button: anyremote_session::Button::Left,
            epoch,
            ..
        } = req.command
        else {
            return;
        };
        let Some(press) = self.hit_tests.drag.active.as_ref() else {
            return;
        };
        if !press.observe_resize
            || press.epoch != epoch
            || press.query.connection != connection
            || press.query.attachment != req.attachment
            || self.viewport.busy()
            || !self.authority.allowed()
        {
            return;
        }
        let Some(active) = self
            .active
            .as_ref()
            .filter(|a| a.identity.id == req.attachment && a.identity.connection_id == connection)
        else {
            return;
        };
        let Ok(view) = active.view.window() else {
            return;
        };
        let Ok(current) = view.target.snapshot() else {
            return;
        };
        if matches!(press.observed(view, &current), Some(Motion::Resizing(_))) {
            self.hit_tests.drag.released = Some(Released {
                query: press.query,
                epoch,
                measured: current,
                at: Instant::now(),
            });
        }
    }

    pub(in crate::runtime) fn record_drag_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
        applied: bool,
    ) {
        let state = &mut self.hit_tests.drag;
        if !applied {
            state.released = None;
        }
        if state.active.as_ref().is_some_and(|p| {
            p.query.connection == connection && p.query.attachment == req.attachment
        }) && (!applied || !matches!(req.command, InputCommand::PointerMove { .. }))
        {
            state.active = None;
        }
        if matches!(req.command, InputCommand::PointerMove { .. }) {
            return;
        }
        let Some(hit) = req.observe_root_drag.filter(|_| applied) else {
            return;
        };
        if !state.offered.as_ref().is_some_and(|(q, ..)| {
            q.connection == connection && q.attachment == req.attachment && q.request == hit
        }) {
            return;
        }
        let Some((q, original, anchor)) = state.offered.take() else {
            return;
        };
        let (point, epoch, mapping) = match &req.command {
            InputCommand::BeginClick {
                point,
                epoch,
                mapping_id,
                button: anyremote_session::Button::Left,
                ..
            }
            | InputCommand::Button {
                point,
                epoch,
                mapping_id,
                button: anyremote_session::Button::Left,
                down: true,
            } => (*point, *epoch, *mapping_id),
            _ => return,
        };
        if q.mapping == mapping && q.point == point {
            state.active = Some(Press {
                query: q,
                original,
                anchor,
                epoch,
                observe_resize: req.observe_root_resize,
                motion: Motion::Undecided,
            });
        }
    }

    pub(in crate::runtime) fn mark_root_drag(&mut self, connection: u64, event: &mut ServerEvent) {
        let ServerEvent::Mapping {
            attachment,
            mapping:
                ViewMapping::Window {
                    window_id,
                    geometry,
                    surfaces,
                },
            root_drag,
            root_resize,
            ..
        } = event
        else {
            return;
        };
        let state = &mut self.hit_tests.drag;
        let q = if let Some(press) = &state.active {
            press.query
        } else if let Some(last) = &state.released {
            last.query
        } else {
            return;
        };
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if connection != q.connection
            || *attachment != q.attachment
            || q.attachment != active.identity.id
            || *window_id != q.window
            || !self.authority.allowed()
            || self.viewport.busy()
            || surfaces.len() != 1
            || surfaces[0].window_id != q.window
            || !surfaces[0].foreground
            || !surfaces[0].enabled
        {
            return;
        }
        let Ok(view) = active.view.window() else {
            return;
        };
        let Ok(current) = view.target.snapshot() else {
            return;
        };
        if !current.foreground
            || !current.visible
            || !current.enabled
            || current.minimized
            || current.maximized
            || *geometry != crate::window_stream::geometry(&current, geometry.capture_origin)
        {
            return;
        }
        if let Some(press) = &mut state.active {
            if let Some(motion) = press.observed(view, &current) {
                press.motion = motion;
                if matches!(motion, Motion::Resizing(_)) {
                    *root_resize = Some(q.request);
                } else {
                    *root_drag = Some(q.request);
                }
            }
        } else if let Some(last) = state.released.take() {
            let keys = view.input.keyboard_state();
            if keys.synchronized
                && keys.epoch == last.epoch
                && !view.input.owns_button(anyremote_input::Button::Left)
                && last.matches(&current, Instant::now())
            {
                *root_resize = Some(q.request);
            }
        }
    }

    pub(in crate::runtime) fn anchored_drag_motion(
        &mut self,
        connection: u64,
        req: &InputRequest,
    ) -> Result<()> {
        let InputCommand::PointerMove {
            epoch,
            mapping_id,
            point,
        } = &req.command
        else {
            anyhow::bail!("expected held motion")
        };
        let press = self
            .hit_tests
            .drag
            .active
            .as_mut()
            .context("root drag has expired")?;
        let q = press.query;
        let original = &press.original;
        ensure!(
            q.connection == connection
                && q.attachment == req.attachment
                && Some(q.request) == req.observe_root_drag
                && press.epoch == *epoch
                && *mapping_id >= q.mapping,
            "stale root press"
        );
        let active = self.active.as_mut().context("inactive source drag")?;
        let view = active.view.window_mut()?;
        ensure!(
            view.target.id() == original.id
                && view.input.owns_button(anyremote_input::Button::Left),
            "source no longer owns the press"
        );
        let current = deferred::prewrite_read(|| view.target.snapshot())?;
        ensure!(
            current.foreground
                && current.visible
                && current.enabled
                && !current.minimized
                && !current.maximized,
            "source drag target changed"
        );
        let gui = native_loop(&view.target, &current);
        if gui.is_some() {
            press.motion = press
                .motion
                .observe(original, &current, press.observe_resize)
                .context("source move/size geometry changed outside the press")?;
        } else {
            ensure!(
                !matches!(press.motion, Motion::Resizing(_)) && original.layout_matches(&current),
                "source no longer owns the resize"
            );
        }
        // Only accept a bounded, actually published scene with this single root.
        // Even a retained capture cannot turn the move into input on another surface.
        ensure!(
            view.stream
                .drag_scene(*mapping_id, &current, |earlier| gui.is_some()
                    && press.motion.admits(original, earlier, &current))?,
            "source drag scene changed"
        );
        let axis = |i: usize, lo: i32, hi: i32| -> Result<i32> {
            ensure!(hi > lo, "empty drag area");
            let desired = i64::from(press.anchor[i]) + i64::from(point[i]) - i64::from(q.point[i]);
            // Expanding an edge can take the next pixel outside its old client.
            // InputController rechecks scope/capture at the actual injection.
            let destination = if press.observe_resize
                && gui
                    .as_ref()
                    .is_some_and(|g| g.hwndCapture == view.target.hwnd())
            {
                desired
            } else {
                desired.clamp(i64::from(lo), i64::from(hi) - 1)
            };
            Ok(i32::try_from(destination - i64::from(lo))?)
        };
        let p = anyremote_windows_control::ClientPoint {
            x: axis(0, current.client.left, current.client.right)?,
            y: axis(1, current.client.top, current.client.bottom)?,
        };
        view.input.move_pointer(*epoch, &current, p)?;
        Ok(())
    }
}
