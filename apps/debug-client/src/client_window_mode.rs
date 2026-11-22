//! Synchronize the OS show state separately from the drawable viewport. Only
//! native user transitions enqueue commands. A directory update never does.
use super::*;
use anyremote_session::{WindowMode, WindowModeAction};

#[derive(Clone, Copy)]
struct LocalChange {
    previous: WindowMode,
    current: WindowMode,
}

impl LocalChange {
    fn action(self, source: Option<WindowMode>) -> WindowModeAction {
        if self.previous == WindowMode::Minimized
            && source == Some(WindowMode::Minimized)
            && self.current != WindowMode::Minimized
        {
            return WindowModeAction::Restore;
        }
        match self.current {
            WindowMode::Normal => WindowModeAction::ShowNormal,
            WindowMode::Maximized => WindowModeAction::Maximize,
            WindowMode::Minimized => WindowModeAction::Minimize,
        }
    }
}

#[derive(Default)]
pub(in crate::client) struct Modes {
    catalog: Option<WindowMode>,
    actual: Option<WindowMode>,
    reflect: Option<WindowMode>,
    local: Option<LocalChange>,
    generation: u64,
    wire: Option<u64>,
    needs_viewport: bool,
}

impl Modes {
    pub(in crate::client) fn observe(&mut self, mode: Option<WindowMode>, opening: bool) {
        let Some(mode) = mode else { return };
        if self.catalog == Some(mode) {
            return;
        }
        let first = self.catalog.replace(mode).is_none();
        self.actual = Some(mode);
        if self.local.is_none() && self.wire.is_none() {
            // Opening a minimized APP already asks the source to restore it.
            if !(opening && mode == WindowMode::Minimized) {
                self.reflect = Some(mode);
            }
            self.needs_viewport |= !first || mode == WindowMode::Maximized;
        }
    }

    pub(in crate::client) fn local(&mut self, previous: WindowMode, current: WindowMode) {
        self.local = Some(LocalChange { previous, current });
        self.reflect = None;
        self.needs_viewport = true;
    }

    pub(in crate::client) fn blocks_input(&self) -> bool {
        self.local.is_some()
            || self.wire.is_some()
            || self.needs_viewport
            || self.actual == Some(WindowMode::Minimized)
    }

    fn reply(&mut self, event: &ServerEvent, attachment: u64) -> Result<()> {
        let Some(wire) = self.wire else { return Ok(()) };
        if event.request_id().is_none_or(|id| id.get() != wire) {
            return Ok(());
        }
        match event {
            ServerEvent::WindowModeResult {
                attachment: id,
                generation,
                mode,
                ..
            } if *id == attachment && *generation == self.generation => {
                self.actual = Some(*mode);
            }
            ServerEvent::Error { attachment: id, .. } if id.is_none_or(|id| id == attachment) => {}
            _ => bail!("unexpected reply to window mode request"),
        }
        self.wire = None;
        if self.local.is_none() {
            self.reflect = self.actual;
        }
        Ok(())
    }

    fn reflect(&mut self, viewer: &Viewer) {
        if self.reflect.is_some_and(|mode| viewer.reflect_mode(mode)) {
            self.reflect = None;
        }
    }
}

impl Client {
    pub(in crate::client) fn window_mode_reply(&mut self, event: &ServerEvent) -> Result<()> {
        for slot in std::iter::once(&mut self.view).chain(self.views.parked.values_mut()) {
            if let Some(id) = slot.attachment {
                slot.modes.reply(event, id)?;
            }
        }
        Ok(())
    }

    pub(in crate::client) fn sync_window_modes(&mut self) -> Result<()> {
        if self.observer.is_none() || !self.core.window_mode_control || !self.core.remote_allowed()
        {
            return Ok(());
        }
        for slot in self.views.parked.values_mut() {
            // Selection may have changed while a user command was pending.
            // Drop any unsent intent for the old target. Its receipt still
            // updates that same HWND when it arrives.
            if slot.modes.local.take().is_some() && slot.modes.wire.is_none() {
                slot.modes.reflect = slot.modes.actual;
            }
            slot.modes.reflect(&slot.viewer);
        }
        let Some(target) = self.viewport_target() else {
            return Ok(());
        };
        if self.view.attachment != Some(target.attachment) || self.restoration.is_some() {
            return Ok(());
        }
        let modes = &mut self.view.modes;
        if modes.wire.is_some() || self.viewport.pending.is_some() {
            return Ok(());
        }
        if let Some(change) = modes.local.take()
            && Some(change.current) != modes.actual
        {
            let generation = modes
                .generation
                .checked_add(1)
                .context("window mode generation exhausted")?;
            let command = Control::SetWindowMode {
                attachment: target.attachment,
                generation,
                action: change.action(modes.actual),
            };
            modes.wire = Some(self.core.control(0, command, Instant::now())?);
            modes.generation = generation;
            return Ok(());
        }
        modes.reflect(&self.view.viewer);
        if modes.reflect.is_some() || modes.actual == Some(WindowMode::Minimized) {
            return Ok(());
        }
        if modes.needs_viewport
            && self.view.configured
            && let Some(local) = self.view.viewer.viewport_after_mode(target.attachment)
        {
            // Require a post-transition presented frame even when the restored
            // client size is identical to the last ordinary viewport.
            modes.needs_viewport = false;
            self.set_viewport(0, local)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::RequestId;

    #[test]
    fn late_results_cannot_undo_a_new_local_restore_or_reissue_old_catalog_state() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Maximized), false);
        modes.local(WindowMode::Maximized, WindowMode::Minimized);
        assert!(modes.reflect.is_none());
        modes.local.take();
        modes.wire = Some(21);
        modes.generation = 1;
        modes.local(WindowMode::Minimized, WindowMode::Maximized);
        let reply = |wire, generation| ServerEvent::WindowModeResult {
            request_id: RequestId::new(wire).unwrap(),
            attachment: 9,
            generation,
            mode: WindowMode::Minimized,
        };
        modes.reply(&reply(20, 1), 9).unwrap();
        assert_eq!(modes.wire, Some(21));
        assert!(modes.reply(&reply(21, 2), 9).is_err());
        modes.reply(&reply(21, 1), 9).unwrap();
        assert!(modes.reflect.is_none());
        let change = modes.local.unwrap();
        assert_eq!(change.action(modes.actual), WindowModeAction::Restore);
        modes.observe(Some(WindowMode::Maximized), false);
        assert_eq!(modes.actual, Some(WindowMode::Minimized));
        assert!(modes.blocks_input());
    }

    #[test]
    fn opening_a_minimized_source_waits_for_restore_and_a_new_viewport() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Minimized), true);
        assert!(modes.blocks_input());
        assert!(modes.reflect.is_none());
        modes.observe(None, false);
        modes.observe(Some(WindowMode::Normal), false);
        assert_eq!(modes.reflect, Some(WindowMode::Normal));
        assert!(modes.needs_viewport);
        assert!(modes.local.is_none());
    }
}
