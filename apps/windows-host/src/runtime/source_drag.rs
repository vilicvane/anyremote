//! Only report what the remote root actually did. A client-area press and
//! all of its input remain owned by the target APP, including a tab tear-out.
use super::*;
use anyremote_session::media::ViewMapping;
use anyremote_windows_control::WindowSnapshot;
use windows::Win32::UI::WindowsAndMessaging::{GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo};

fn native_loop(target: &TrackedWindow, snapshot: &WindowSnapshot) -> bool {
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the retained target supplies the thread identity. Only the caller's
    // initialized structure is written; no message enters the source process.
    unsafe { GetGUIThreadInfo(snapshot.thread_id, &mut gui) }.is_ok()
        && gui.flags.contains(GUI_INMOVESIZE)
        && gui.hwndMoveSize == target.hwnd()
        && target.validate().is_ok()
}

#[derive(Default)]
pub(super) struct State {
    pub(super) offered: Option<(Query, WindowSnapshot, [i32; 2])>,
    active: Option<(Query, WindowSnapshot, [i32; 2], u64)>,
}

impl Runtime {
    pub(in crate::runtime) fn record_drag_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
        applied: bool,
    ) {
        let state = &mut self.hit_tests.drag;
        if state
            .active
            .as_ref()
            .is_some_and(|(q, ..)| q.connection == connection && q.attachment == req.attachment)
            && (!applied || !matches!(req.command, InputCommand::PointerMove { .. }))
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
            state.active = Some((q, original, anchor, epoch));
        }
    }

    pub(in crate::runtime) fn mark_root_drag(&self, connection: u64, event: &mut ServerEvent) {
        let ServerEvent::Mapping {
            attachment,
            mapping:
                ViewMapping::Window {
                    window_id,
                    geometry,
                    surfaces,
                },
            root_drag,
            ..
        } = event
        else {
            return;
        };
        let Some((q, original, _, epoch)) = &self.hit_tests.drag.active else {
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
        let keys = view.input.keyboard_state();
        if !keys.synchronized
            || keys.epoch != *epoch
            || !view.input.owns_button(anyremote_input::Button::Left)
            || original.id != view.target.id()
            || geometry.layout_revision != original.layout_revision
        {
            return;
        }
        let Ok(current) = view.target.snapshot() else {
            return;
        };
        if !current.foreground
            || !current.visible
            || !current.enabled
            || current.minimized
            || current.maximized
            || !original.layout_matches(&current)
            || current.input_revision != geometry.input_revision
        {
            return;
        }
        if native_loop(&view.target, &current) {
            *root_drag = Some(q.request);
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
        let (q, original, anchor, held_epoch) = self
            .hit_tests
            .drag
            .active
            .as_ref()
            .context("root drag has expired")?;
        ensure!(
            q.connection == connection
                && q.attachment == req.attachment
                && Some(q.request) == req.observe_root_drag
                && *held_epoch == *epoch,
            "stale root press"
        );
        let active = self.active.as_mut().context("inactive source drag")?;
        let view = active.view.window_mut()?;
        ensure!(
            view.target.id() == original.id
                && view.input.owns_button(anyremote_input::Button::Left),
            "source no longer owns the press"
        );
        let current = view.target.snapshot()?;
        ensure!(
            current.foreground
                && current.visible
                && current.enabled
                && !current.minimized
                && !current.maximized
                && current.layout_revision == original.layout_revision,
            "source drag target changed"
        );
        // Only accept a bounded, actually published scene with this single root.
        // Even a retained capture cannot turn the move into input on another surface.
        ensure!(
            view.stream
                .drag_scene(*mapping_id, &current, native_loop(&view.target, &current))?,
            "source drag scene changed"
        );
        let axis = |i: usize, lo: i32, hi: i32| -> Result<i32> {
            ensure!(hi > lo, "empty drag area");
            let desired = i64::from(anchor[i]) + i64::from(point[i]) - i64::from(q.point[i]);
            Ok(i32::try_from(
                desired.clamp(i64::from(lo), i64::from(hi) - 1) - i64::from(lo),
            )?)
        };
        let p = anyremote_windows_control::ClientPoint {
            x: axis(0, current.client.left, current.client.right)?,
            y: axis(1, current.client.top, current.client.bottom)?,
        };
        view.input.move_pointer(*epoch, &current, p)?;
        Ok(())
    }
}
