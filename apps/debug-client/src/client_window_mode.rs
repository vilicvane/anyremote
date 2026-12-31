//! Synchronize the OS show state separately from the drawable viewport. Only
//! native user transitions enqueue commands. A directory update never does.
use super::*;
use anyremote_session::{ActivationOutcome, ErrorCode, WindowMode, WindowModeAction};

#[derive(Clone, Copy)]
struct LocalChange {
    previous: WindowMode,
    current: WindowMode,
    requested_foreground: bool,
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
    sent_action: Option<WindowModeAction>,
    minimize_retries: u8,
    /// Wire ID and source root for the user's explicit foreground request.
    activation: Option<(u64, u64)>,
    needs_viewport: bool,
    /// Local HWND was maximized in the background by a display-topology layout
    /// restore; keep it maximized without un-maximizing via `reflect`, and sync
    /// `Maximize` to the host as soon as this window becomes focused.
    deferred_maximize: bool,
}

impl Modes {
    pub(in crate::client) fn in_flight(&self) -> bool {
        self.wire.is_some() || self.activation.is_some()
    }

    pub(in crate::client) fn observe(&mut self, mode: Option<WindowMode>, opening: bool) {
        let Some(mode) = mode else { return };
        if mode == WindowMode::Maximized {
            self.deferred_maximize = false;
        }
        if self.catalog == Some(mode) {
            return;
        }
        let first = self.catalog.replace(mode).is_none();
        self.actual = Some(mode);
        if self.local.is_none() && self.wire.is_none() {
            if self.deferred_maximize && mode == WindowMode::Normal {
                return;
            }
            // Opening a minimized APP already asks the source to restore it.
            if !(opening && mode == WindowMode::Minimized) {
                self.reflect = Some(mode);
            }
            self.needs_viewport |= !first || mode == WindowMode::Maximized;
        }
    }

    pub(in crate::client) fn local(&mut self, previous: WindowMode, current: WindowMode) {
        self.deferred_maximize = false;
        self.local = Some(LocalChange {
            previous,
            current,
            requested_foreground: false,
        });
        self.reflect = None;
        self.needs_viewport = true;
        self.minimize_retries = 0;
    }

    pub(in crate::client) fn defer_local_maximize(&mut self) {
        self.deferred_maximize = true;
        self.local = None;
        self.reflect = None;
    }

    /// Record that the local viewer has already restored itself in lockstep
    /// with a remote drag-to-restore transition, without triggering a deferred
    /// `reflect_mode` / `set_viewport` that would cancel the native move loop.
    pub(in crate::client) fn accept_remote_normal(&mut self) {
        self.deferred_maximize = false;
        self.catalog = Some(WindowMode::Normal);
        self.actual = Some(WindowMode::Normal);
        self.reflect = None;
        self.local = None;
        self.needs_viewport = false;
    }

    pub(in crate::client) fn blocks_input(&self) -> bool {
        self.local.is_some()
            || self.wire.is_some()
            || self.activation.is_some()
            || self.needs_viewport
            || self.actual == Some(WindowMode::Minimized)
    }

    fn reply(&mut self, event: &ServerEvent, attachment: u64) -> Result<()> {
        if let Some((wire, root)) = self.activation
            && event.request_id().is_some_and(|id| id.get() == wire)
        {
            let granted = match event {
                ServerEvent::Activation {
                    attachment: id,
                    window,
                    outcome,
                    ..
                } if *id == attachment && window.window_id == root => {
                    *outcome == ActivationOutcome::Foreground && window.foreground
                }
                ServerEvent::Error { attachment: id, .. }
                    if id.is_none_or(|id| id == attachment) =>
                {
                    false
                }
                _ => bail!("unexpected reply to window mode activation"),
            };
            self.activation = None;
            if !granted && self.local.is_some_and(|change| change.requested_foreground) {
                self.discard_local();
            }
            return Ok(());
        }
        let Some(wire) = self.wire else { return Ok(()) };
        if event.request_id().is_none_or(|id| id.get() != wire) {
            return Ok(());
        }
        let sent = self.sent_action.take();
        let mut transient_error = false;
        match event {
            ServerEvent::WindowModeResult {
                attachment: id,
                generation,
                mode,
                ..
            } if *id == attachment && *generation == self.generation => {
                self.actual = Some(*mode);
                self.minimize_retries = 0;
            }
            ServerEvent::Error {
                attachment: id,
                error,
                ..
            } if id.is_none_or(|id| id == attachment) => {
                transient_error = matches!(
                    error.code,
                    ErrorCode::Busy | ErrorCode::StaleGeometry | ErrorCode::CleanupPending
                );
            }
            _ => bail!("unexpected reply to window mode request"),
        }
        self.wire = None;
        if self.local.is_none() {
            if sent == Some(WindowModeAction::Minimize) {
                if transient_error && self.minimize_retries < 3 {
                    self.minimize_retries += 1;
                    self.local = Some(LocalChange {
                        previous: self.actual.unwrap_or(WindowMode::Normal),
                        current: WindowMode::Minimized,
                        requested_foreground: false,
                    });
                } else if self.actual == Some(WindowMode::Minimized) {
                    self.reflect = Some(WindowMode::Minimized);
                } else {
                    // Never force a user-minimized local window back onto the
                    // screen when the remote app refused or failed to minimize.
                    self.reflect = None;
                }
            } else {
                self.reflect = self.actual;
            }
        }
        Ok(())
    }

    fn reflect(&mut self, viewer: &Viewer) {
        if self.reflect.is_some_and(|mode| viewer.reflect_mode(mode)) {
            self.reflect = None;
        }
    }

    fn discard_local(&mut self) {
        if self.local.take().is_some() && self.wire.is_none() {
            self.reflect = self.actual;
        }
    }

    pub(super) fn lost_focus(&mut self) {
        if self
            .local
            .is_some_and(|change| change.action(self.actual) == WindowModeAction::Maximize)
        {
            self.discard_local();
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
        for (id, slot) in &mut self.views.parked {
            // A title-bar click or external window manager (e.g. PowerToys
            // FancyZones) can transition a parked window before SelectView
            // completes. Preserve local Minimize and Normal/un-maximize
            // intents so a snapped/restored window never snaps back to
            // fullscreen on click; only discard unfocused Maximize intents.
            if let Some(change) = slot.modes.local {
                if change.current == WindowMode::Minimized {
                    slot.modes.local = None;
                    slot.modes.reflect = None;
                } else if change.action(slot.modes.actual) == WindowModeAction::Maximize
                    && !((self.views.native_selection == Some(*id)
                        || self.views.focus_request == Some(*id))
                        && slot.viewer.has_input_focus())
                {
                    slot.modes.discard_local();
                } else if change.current == WindowMode::Normal
                    && slot.modes.actual == Some(WindowMode::Maximized)
                {
                    slot.modes.reflect = None;
                }
            }
            slot.modes.reflect(&slot.viewer);
        }
        let Some(target) = self.viewport_target() else {
            return Ok(());
        };
        if self.view.attachment != Some(target.attachment)
            || self.restoration.is_some()
            || self.core.input_view_changing()
            || self.views.deferred_api_view.is_some()
        {
            return Ok(());
        }
        let modes = &mut self.view.modes;
        if modes.wire.is_some()
            || modes.activation.is_some()
            || self.viewport.pending.is_some()
            || self.views.layout.pending()
        {
            return Ok(());
        }
        if modes.deferred_maximize && self.view.viewer.has_input_focus() {
            modes.deferred_maximize = false;
            if modes.actual != Some(WindowMode::Maximized) {
                modes.local(
                    modes.actual.unwrap_or(WindowMode::Normal),
                    WindowMode::Maximized,
                );
            }
        }
        if let Some(change) = modes.local
            && Some(change.current) != modes.actual
            && change.action(modes.actual) == WindowModeAction::Maximize
        {
            if !self.view.viewer.has_input_focus() {
                modes.discard_local();
            } else if !change.requested_foreground
                && !self
                    .core
                    .windows
                    .iter()
                    .any(|w| w.window_id == target.root && w.foreground)
            {
                // Maximizing activates a native window. Give Windows one
                // ordinary activation request before asking to maximize it.
                let wire = self.core.control(
                    0,
                    Control::Activate {
                        attachment: target.attachment,
                    },
                    Instant::now(),
                )?;
                modes.activation = Some((wire, target.root));
                modes.local = Some(LocalChange {
                    requested_foreground: true,
                    ..change
                });
                return Ok(());
            }
        }
        if let Some(change) = modes.local.take()
            && Some(change.current) != modes.actual
        {
            let generation = modes
                .generation
                .checked_add(1)
                .context("window mode generation exhausted")?;
            let action = change.action(modes.actual);
            let command = Control::SetWindowMode {
                attachment: target.attachment,
                generation,
                action,
            };
            modes.wire = Some(self.core.control(0, command, Instant::now())?);
            modes.sent_action = Some(action);
            modes.generation = generation;
            return Ok(());
        }
        // The source publishes its show state before pixels for that state can
        // arrive. Prepare the next viewport on the existing attachment while
        // the user still sees the previous, correctly sized window.
        if self
            .viewport
            .mode_change
            .is_some_and(|change| Some(change.mode) != modes.reflect)
        {
            self.viewport.mode_change = None;
        }
        if let Some(change) = self.viewport.mode_change {
            if !self.viewport.failed() && !self.viewport.frame_ready(self.view.video.header()) {
                return Ok(());
            }
            modes.reflect(&self.view.viewer);
            if modes.reflect.is_some() {
                return Ok(());
            }
            self.viewport.mode_change = None;
            if !self.viewport.failed()
                && let Some(actual) = self.view.viewer.viewport_after_mode(target.attachment)
                && actual == change.local
            {
                modes.needs_viewport = false;
                if let Some(size) = change.native_size {
                    self.view.viewer.accept_native_size_for_mode(
                        target.attachment,
                        actual,
                        size,
                    )?;
                }
                return self.resume_viewport();
            }
            // A monitor or window constraint changed while media was in flight.
            // Use the normal post-transition negotiation with the actual HWND.
        } else if let Some(mode) = modes.reflect
            && self.view.configured
            && self
                .view
                .video
                .header()
                .is_some_and(|h| h.attachment == target.attachment)
            && let Some(local) = self.view.viewer.viewport_for_mode(mode)
        {
            self.set_viewport(0, local)?;
            self.viewport.mode_change = Some(viewport_state::ModeViewport {
                mode,
                local,
                native_size: None,
            });
            return Ok(());
        }
        modes.reflect(&self.view.viewer);
        if modes.reflect == Some(WindowMode::Maximized)
            && self.defer_window_focus
            && self.view.configured
            && self.view.picture.awaiting_initial_viewport()
            && let Some(source) = self
                .core
                .windows
                .iter()
                .find(|w| w.window_id == target.root)
            && let Some(local) = self
                .view
                .viewer
                .viewport_before_maximize(target.attachment, source)
        {
            // Maximizing needs local foreground, which the launcher grants only
            // after a presented frame. Negotiate that frame without activating
            // the HWND; needs_viewport keeps input gated until the real maximize.
            self.set_viewport(0, local)?;
            return Ok(());
        }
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
    fn only_the_confirmed_foreground_request_can_resume_the_title_bar_action() {
        let init = || {
            let mut modes = Modes::default();
            modes.observe(Some(WindowMode::Normal), false);
            modes.local(WindowMode::Normal, WindowMode::Maximized);
            modes.local.as_mut().unwrap().requested_foreground = true;
            modes.activation = Some((15, 20));
            modes
        };
        let reply = |id, outcome, foreground| ServerEvent::Activation {
            request_id: RequestId::new(id).unwrap(),
            attachment: 7,
            outcome,
            window: crate::test_support::window(foreground, 1),
        };
        let granted = reply(15, ActivationOutcome::Foreground, true);
        let denied = reply(15, ActivationOutcome::NotForeground, false);
        let mut modes = init();
        modes
            .reply(&reply(14, ActivationOutcome::Foreground, true), 7)
            .unwrap();
        assert_eq!(modes.activation, Some((15, 20)));
        assert!(modes.reply(&granted, 8).is_err());
        modes.reply(&granted, 7).unwrap();
        assert!(modes.activation.is_none());
        assert!(modes.local.unwrap().requested_foreground);

        let mut modes = init();
        modes.reply(&denied, 7).unwrap();
        assert!(modes.local.is_none());
        assert_eq!(modes.reflect, Some(WindowMode::Normal));
        let mut modes = init();
        modes.lost_focus();
        modes.reply(&granted, 7).unwrap();
        assert!(modes.local.is_none());
        let mut modes = init();
        modes.local(WindowMode::Maximized, WindowMode::Minimized);
        modes.reply(&denied, 7).unwrap();
        assert_eq!(
            modes.local.unwrap().action(modes.actual),
            WindowModeAction::Minimize
        );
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

    #[test]
    fn initial_maximize_and_restore_to_maximize_keep_input_gated() {
        for minimized_first in [false, true] {
            let mut modes = Modes::default();
            if minimized_first {
                modes.observe(Some(WindowMode::Minimized), true);
            }
            modes.observe(Some(WindowMode::Maximized), !minimized_first);
            assert_eq!(modes.reflect, Some(WindowMode::Maximized));
            assert!(modes.blocks_input());
            assert!(modes.needs_viewport);
            assert!(modes.local.is_none());
        }
    }

    #[test]
    fn accept_remote_normal_clears_pending_mode_reflection_after_drag_to_restore() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Maximized), false);
        assert!(modes.blocks_input());
        modes.accept_remote_normal();
        assert!(!modes.blocks_input());
        assert!(modes.reflect.is_none());
        assert_eq!(modes.actual, Some(WindowMode::Normal));
        // Subsequent catalog delivery of Normal is a no-op and does not re-gate input.
        modes.observe(Some(WindowMode::Normal), false);
        assert!(!modes.blocks_input());
        assert!(modes.reflect.is_none());
    }

    #[test]
    fn failed_or_transient_minimize_never_unminimizes_the_local_window() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Normal), false);
        modes.local(WindowMode::Normal, WindowMode::Minimized);
        modes.local.take();
        modes.wire = Some(30);
        modes.sent_action = Some(WindowModeAction::Minimize);
        modes.generation = 1;

        // Transient host error schedules a bounded retry without popping the window back up.
        modes
            .reply(
                &ServerEvent::Error {
                    request_id: RequestId::new(30).unwrap(),
                    attachment: Some(9),
                    error: anyremote_session::Failure {
                        code: ErrorCode::Busy,
                        message: "window catalog changed".into(),
                    },
                },
                9,
            )
            .unwrap();
        assert!(modes.reflect.is_none());
        assert_eq!(modes.local.map(|c| c.current), Some(WindowMode::Minimized));

        // Permanent refusal or Normal reply still keeps the user's local window minimized.
        modes.local.take();
        modes.wire = Some(31);
        modes.sent_action = Some(WindowModeAction::Minimize);
        modes.generation = 2;
        modes
            .reply(
                &ServerEvent::WindowModeResult {
                    request_id: RequestId::new(31).unwrap(),
                    attachment: 9,
                    generation: 2,
                    mode: WindowMode::Normal,
                },
                9,
            )
            .unwrap();
        assert!(modes.reflect.is_none());
        assert!(modes.local.is_none());
    }

    #[test]
    fn parked_unmaximize_keeps_normal_intent_instead_of_rearming_maximize() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Maximized), false);
        assert_eq!(modes.reflect, Some(WindowMode::Maximized));

        // External window manager (e.g. PowerToys FancyZones) moves the
        // maximized window into a Normal zone while unfocused/parked.
        modes.local(WindowMode::Maximized, WindowMode::Normal);
        assert!(modes.reflect.is_none());
        assert_eq!(
            modes.local.map(|c| c.action(modes.actual)),
            Some(WindowModeAction::ShowNormal)
        );
        // Focus loss must not discard the Normal intent or re-arm Maximized.
        modes.lost_focus();
        assert!(modes.reflect.is_none());
        assert_eq!(modes.local.map(|c| c.current), Some(WindowMode::Normal));
    }

    #[test]
    fn deferred_maximize_survives_normal_observation_without_blocking_viewport() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Normal), false);
        modes.reflect = None;
        modes.needs_viewport = false;
        modes.defer_local_maximize();
        assert!(modes.deferred_maximize);
        assert!(!modes.blocks_input());
        assert!(modes.reflect.is_none());
        // A remote Normal observation must not trigger reflect(Normal) to undo
        // our locally maximized window.
        modes.catalog = None;
        modes.observe(Some(WindowMode::Normal), false);
        assert!(modes.reflect.is_none());
        assert!(modes.deferred_maximize);
        // Once remote catches up to Maximized, the deferred flag clears cleanly.
        modes.observe(Some(WindowMode::Maximized), false);
        assert!(!modes.deferred_maximize);
    }
}
