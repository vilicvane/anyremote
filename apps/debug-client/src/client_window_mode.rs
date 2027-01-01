//! Synchronize the OS show state separately from the drawable viewport. Only
//! native user transitions enqueue commands. A directory update never does.
use super::*;
use anyremote_session::{ActivationOutcome, ErrorCode, WindowMode, WindowModeAction};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DeferredMaximize {
    #[default]
    None,
    /// Local HWND was maximized in the background by a reconnect/layout restore
    /// while the remote source was not yet maximized; keep the local HWND
    /// maximized without un-maximizing via `reflect`, and sync `Maximize` to
    /// the host as soon as this window is focused and remote is `Normal`.
    Armed,
    /// A deferred maximize attempt failed transiently (or activation was
    /// denied) while focused; keep the local HWND maximized without spinning
    /// and re-arm on the next focus transition or remote foreground gain edge.
    PausedUntilRefocus,
}

#[derive(Clone, Copy)]
struct LocalChange {
    previous: WindowMode,
    current: WindowMode,
    requested_foreground: bool,
    from_deferred: bool,
    force_activate: bool,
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
    /// Local HWND mode pinned as authoritative when rebinding a suspended
    /// mapped window after Full Desktop mode (Decision 1-A). Cleared once the
    /// remote source converges to this mode or the user explicitly changes the
    /// local window mode.
    authoritative_local: Option<WindowMode>,
    generation: u64,
    wire: Option<u64>,
    sent_action: Option<WindowModeAction>,
    sent_from_deferred: bool,
    minimize_retries: u8,
    maximize_retries: u8,
    /// Wire ID and source root for the user's explicit foreground request.
    activation: Option<(u64, u64)>,
    needs_viewport: bool,
    deferred_maximize: DeferredMaximize,
}

impl Modes {
    pub(in crate::client) fn in_flight(&self) -> bool {
        self.wire.is_some() || self.activation.is_some()
    }

    pub(in crate::client) fn authoritative_local(&self) -> Option<WindowMode> {
        self.authoritative_local
    }

    pub(in crate::client) fn has_pending_local(&self) -> bool {
        self.local.is_some() || self.wire.is_some() || self.activation.is_some()
    }

    pub(in crate::client) fn suppresses_zoomed_viewport(&self) -> bool {
        self.authoritative_local == Some(WindowMode::Maximized)
            || self.deferred_maximize != DeferredMaximize::None
    }

    /// Pins the local HWND's live show state as authoritative across a
    /// Full Desktop -> Window mode rebind so remote mode changes made during
    /// Desktop mode never pull the local HWND away from its original state.
    pub(in crate::client) fn pin_local_mode(&mut self, local: WindowMode) {
        self.authoritative_local = Some(local);
        self.reflect = None;
        self.local = None;
        self.deferred_maximize = if local == WindowMode::Maximized {
            DeferredMaximize::Armed
        } else {
            DeferredMaximize::None
        };
    }

    pub(in crate::client) fn observe(&mut self, mode: Option<WindowMode>, opening: bool) {
        let Some(mode) = mode else { return };
        if mode == WindowMode::Maximized {
            self.deferred_maximize = DeferredMaximize::None;
            self.maximize_retries = 0;
        }
        if let Some(pinned) = self.authoritative_local {
            let first = self.catalog.replace(mode).is_none();
            self.actual = Some(mode);
            if mode == pinned {
                self.authoritative_local = None;
                self.deferred_maximize = DeferredMaximize::None;
                self.reflect = None;
                self.needs_viewport |= !first || mode == WindowMode::Maximized;
                return;
            }
            self.reflect = None;
            if self.local.is_none() && self.wire.is_none() {
                match (pinned, mode) {
                    (WindowMode::Maximized, _) => {
                        self.deferred_maximize = DeferredMaximize::Armed;
                    }
                    (WindowMode::Normal, WindowMode::Maximized) => {
                        self.local = Some(LocalChange {
                            previous: WindowMode::Maximized,
                            current: WindowMode::Normal,
                            requested_foreground: false,
                            from_deferred: false,
                            force_activate: false,
                        });
                        self.needs_viewport = true;
                        self.maximize_retries = 0;
                    }
                    (WindowMode::Normal, WindowMode::Minimized) | (WindowMode::Minimized, _) => {}
                    _ => {}
                }
            }
            return;
        }
        if self.catalog == Some(mode) {
            return;
        }
        let first = self.catalog.replace(mode).is_none();
        self.actual = Some(mode);
        if self.local.is_none() && self.wire.is_none() {
            if self.deferred_maximize != DeferredMaximize::None && mode == WindowMode::Normal {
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
        self.authoritative_local = None;
        self.deferred_maximize = DeferredMaximize::None;
        self.local = Some(LocalChange {
            previous,
            current,
            requested_foreground: false,
            from_deferred: false,
            force_activate: false,
        });
        self.reflect = None;
        self.needs_viewport = true;
        self.minimize_retries = 0;
        self.maximize_retries = 0;
    }

    pub(in crate::client) fn defer_local_maximize(&mut self) {
        self.deferred_maximize = if self.actual == Some(WindowMode::Maximized) {
            DeferredMaximize::None
        } else {
            DeferredMaximize::Armed
        };
        self.local = None;
        self.reflect = None;
        self.maximize_retries = 0;
    }

    /// Promotes an armed deferred maximize into an active `Maximize` transition
    /// once the local viewer has input focus and the remote source is settled
    /// in `Normal` (never while minimized/restoring, where `LocalChange` would
    /// emit `Restore` instead of `Maximize`). Returns `true` when promoted so
    /// callers can clear stale pre-maximize layout state before viewport/input.
    pub(in crate::client) fn promote_deferred_maximize(
        &mut self,
        focused: bool,
        restoring: bool,
    ) -> bool {
        if !focused
            || restoring
            || self.deferred_maximize != DeferredMaximize::Armed
            || self.actual != Some(WindowMode::Normal)
            || self.local.is_some()
            || self.wire.is_some()
            || self.activation.is_some()
        {
            return false;
        }
        self.deferred_maximize = DeferredMaximize::None;
        self.local = Some(LocalChange {
            previous: WindowMode::Normal,
            current: WindowMode::Maximized,
            requested_foreground: false,
            from_deferred: true,
            force_activate: false,
        });
        self.reflect = None;
        self.needs_viewport = true;
        self.maximize_retries = 0;
        true
    }

    pub(in crate::client) fn rearm_deferred_maximize_on_focus(&mut self) {
        if self.deferred_maximize == DeferredMaximize::PausedUntilRefocus {
            self.deferred_maximize = DeferredMaximize::Armed;
            self.maximize_retries = 0;
        }
    }

    pub(in crate::client) fn rearm_deferred_maximize_on_foreground_edge(&mut self) {
        if self.deferred_maximize == DeferredMaximize::PausedUntilRefocus {
            self.deferred_maximize = DeferredMaximize::Armed;
            self.maximize_retries = 0;
        }
    }

    /// Clears stale wire/catalog state when a viewer HWND is suspended across a
    /// temporary secure-desktop interruption (e.g. UAC), while keeping any
    /// unfinished deferred maximize armed for post-resume convergence.
    pub(in crate::client) fn on_suspend(&mut self) {
        let was_deferred = self.deferred_maximize != DeferredMaximize::None
            || self.sent_from_deferred
            || self.local.is_some_and(|c| c.from_deferred);
        self.catalog = None;
        self.actual = None;
        self.reflect = None;
        self.local = None;
        self.authoritative_local = None;
        self.wire = None;
        self.sent_action = None;
        self.sent_from_deferred = false;
        self.activation = None;
        self.minimize_retries = 0;
        self.maximize_retries = 0;
        self.needs_viewport = false;
        self.deferred_maximize = if was_deferred {
            DeferredMaximize::Armed
        } else {
            DeferredMaximize::None
        };
    }

    /// Record that the local viewer has already restored itself in lockstep
    /// with a remote drag-to-restore transition, without triggering a deferred
    /// `reflect_mode` / `set_viewport` that would cancel the native move loop.
    pub(in crate::client) fn accept_remote_normal(&mut self) {
        self.authoritative_local = None;
        self.deferred_maximize = DeferredMaximize::None;
        self.catalog = Some(WindowMode::Normal);
        self.actual = Some(WindowMode::Normal);
        self.reflect = None;
        self.local = None;
        self.needs_viewport = false;
        self.maximize_retries = 0;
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
            if !granted
                && let Some(change) = self.local
                && change.requested_foreground
            {
                if change.from_deferred {
                    self.local = None;
                    self.deferred_maximize = DeferredMaximize::PausedUntilRefocus;
                    self.needs_viewport = false;
                    self.reflect = None;
                    self.maximize_retries = 0;
                } else {
                    self.discard_local();
                }
            }
            return Ok(());
        }
        let Some(wire) = self.wire else { return Ok(()) };
        if event.request_id().is_none_or(|id| id.get() != wire) {
            return Ok(());
        }
        let sent = self.sent_action.take();
        let sent_from_deferred = std::mem::take(&mut self.sent_from_deferred);
        let mut transient_error = false;
        let mut not_foreground = false;
        match event {
            ServerEvent::WindowModeResult {
                attachment: id,
                generation,
                mode,
                ..
            } if *id == attachment && *generation == self.generation => {
                self.actual = Some(*mode);
                self.minimize_retries = 0;
                self.maximize_retries = 0;
                if *mode == WindowMode::Maximized {
                    self.deferred_maximize = DeferredMaximize::None;
                }
                if self.authoritative_local == Some(*mode) {
                    self.authoritative_local = None;
                }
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
                not_foreground = error.code == ErrorCode::NotForeground;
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
                        from_deferred: false,
                        force_activate: false,
                    });
                } else if self.actual == Some(WindowMode::Minimized) {
                    self.reflect = Some(WindowMode::Minimized);
                } else {
                    // Never force a user-minimized local window back onto the
                    // screen when the remote app refused or failed to minimize.
                    self.reflect = None;
                }
            } else if sent == Some(WindowModeAction::Maximize) {
                if self.actual == Some(WindowMode::Maximized) {
                    self.reflect = Some(WindowMode::Maximized);
                } else if (transient_error || not_foreground) && self.maximize_retries < 3 {
                    self.maximize_retries += 1;
                    self.local = Some(LocalChange {
                        previous: self.actual.unwrap_or(WindowMode::Normal),
                        current: WindowMode::Maximized,
                        requested_foreground: false,
                        from_deferred: sent_from_deferred,
                        force_activate: not_foreground,
                    });
                    self.needs_viewport = true;
                    self.reflect = None;
                } else if sent_from_deferred && (transient_error || not_foreground) {
                    // Never destructively un-maximize a restored maximized
                    // window when the host was merely busy or foreground was
                    // transiently contested; wait for a refocus or foreground edge.
                    self.deferred_maximize = DeferredMaximize::PausedUntilRefocus;
                    self.needs_viewport = false;
                    self.reflect = None;
                    self.maximize_retries = 0;
                } else {
                    self.reflect = self.actual;
                    self.maximize_retries = 0;
                    self.deferred_maximize = DeferredMaximize::None;
                }
            } else if sent == Some(WindowModeAction::ShowNormal)
                && self.authoritative_local == Some(WindowMode::Normal)
            {
                if self.actual == Some(WindowMode::Normal) {
                    self.authoritative_local = None;
                    self.reflect = Some(WindowMode::Normal);
                } else if transient_error && self.maximize_retries < 3 {
                    self.maximize_retries += 1;
                    self.local = Some(LocalChange {
                        previous: self.actual.unwrap_or(WindowMode::Maximized),
                        current: WindowMode::Normal,
                        requested_foreground: false,
                        from_deferred: false,
                        force_activate: false,
                    });
                    self.needs_viewport = true;
                    self.reflect = None;
                } else {
                    // Never pull a pinned Normal local HWND to remote Maximized.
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

    fn discard_unfocused_maximize(&mut self) {
        if let Some(change) = self.local
            && change.action(self.actual) == WindowModeAction::Maximize
        {
            if change.from_deferred {
                self.local = None;
                if self.wire.is_none() {
                    self.deferred_maximize = DeferredMaximize::Armed;
                    self.needs_viewport = false;
                    self.reflect = None;
                    self.maximize_retries = 0;
                }
            } else {
                self.discard_local();
            }
        }
    }

    pub(super) fn lost_focus(&mut self) {
        if self.deferred_maximize == DeferredMaximize::PausedUntilRefocus {
            self.deferred_maximize = DeferredMaximize::Armed;
            self.maximize_retries = 0;
        }
        self.discard_unfocused_maximize();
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
                    slot.modes.discard_unfocused_maximize();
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
            || self.core.input.activation_in_flight()
            || self.viewport.pending.is_some()
            || self.views.layout.pending()
        {
            return Ok(());
        }
        if modes.promote_deferred_maximize(
            self.view.viewer.has_input_focus(),
            self.restoration.is_some(),
        ) {
            self.view.layout = None;
        }
        if let Some(change) = modes.local
            && Some(change.current) != modes.actual
            && change.action(modes.actual) == WindowModeAction::Maximize
        {
            if !self.view.viewer.has_input_focus() {
                modes.discard_unfocused_maximize();
            } else if !change.requested_foreground
                && (change.force_activate
                    || !self
                        .core
                        .windows
                        .iter()
                        .any(|w| w.window_id == target.root && w.foreground))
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
                    force_activate: false,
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
            modes.sent_from_deferred = change.from_deferred;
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
        assert_eq!(modes.deferred_maximize, DeferredMaximize::Armed);
        assert!(!modes.blocks_input());
        assert!(modes.reflect.is_none());
        // A remote Normal observation must not trigger reflect(Normal) to undo
        // our locally maximized window.
        modes.catalog = None;
        modes.observe(Some(WindowMode::Normal), false);
        assert!(modes.reflect.is_none());
        assert_eq!(modes.deferred_maximize, DeferredMaximize::Armed);
        // Once remote catches up to Maximized, the deferred flag clears cleanly.
        modes.observe(Some(WindowMode::Maximized), false);
        assert_eq!(modes.deferred_maximize, DeferredMaximize::None);
    }

    #[test]
    fn deferred_maximize_promotion_waits_for_focus_and_normal_remote_mode() {
        let mut modes = Modes::default();
        modes.defer_local_maximize();

        // Unknown (`None`) and `Minimized` remote states must NOT promote (which
        // would emit `Restore` instead of `Maximize` or collide with OpenStep::Restore).
        assert!(!modes.promote_deferred_maximize(true, false));
        modes.observe(Some(WindowMode::Minimized), true);
        assert!(!modes.promote_deferred_maximize(true, false));

        // Remote un-minimizes to `Normal`: suppressed from reflecting Normal,
        // still gated while unfocused or while restoration is in progress.
        modes.observe(Some(WindowMode::Normal), false);
        assert!(modes.reflect.is_none());
        assert!(!modes.promote_deferred_maximize(false, false));
        assert!(!modes.promote_deferred_maximize(true, true));

        // Focused & settled Normal immediately promotes to Maximize with `from_deferred`.
        assert!(modes.promote_deferred_maximize(true, false));
        let change = modes.local.expect("promoted maximize");
        assert_eq!(change.action(modes.actual), WindowModeAction::Maximize);
        assert!(change.from_deferred);
        assert!(modes.blocks_input());
        assert_eq!(modes.deferred_maximize, DeferredMaximize::None);

        // If the remote source is already Maximized, re-deferring cancels any
        // queued unmaximize without arming a stale deferred maximize that would
        // later mask a remote Maximized -> Normal transition.
        modes.local = None;
        modes.observe(Some(WindowMode::Maximized), false);
        modes.local(WindowMode::Maximized, WindowMode::Normal);
        modes.defer_local_maximize();
        assert!(modes.local.is_none());
        assert_eq!(modes.deferred_maximize, DeferredMaximize::None);
        modes.observe(Some(WindowMode::Normal), false);
        assert_eq!(modes.reflect, Some(WindowMode::Normal));
    }

    #[test]
    fn deferred_maximize_retries_transient_errors_and_never_unmaximizes_on_busy_or_focus_loss() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Normal), false);
        modes.defer_local_maximize();
        assert!(modes.promote_deferred_maximize(true, false));

        // Focus loss before sending reverts cleanly to Armed without reflecting Normal.
        modes.lost_focus();
        assert!(modes.local.is_none());
        assert!(modes.reflect.is_none());
        assert!(!modes.blocks_input());
        assert_eq!(modes.deferred_maximize, DeferredMaximize::Armed);

        // Refocus promotes again; denied activation pauses until refocus (no spin, no unmaximize).
        assert!(modes.promote_deferred_maximize(true, false));
        modes.local.as_mut().unwrap().requested_foreground = true;
        let denied_window = crate::test_support::window(false, 1);
        modes.activation = Some((40, denied_window.window_id));
        modes
            .reply(
                &ServerEvent::Activation {
                    request_id: RequestId::new(40).unwrap(),
                    attachment: 7,
                    outcome: ActivationOutcome::NotForeground,
                    window: denied_window,
                },
                7,
            )
            .unwrap();
        assert!(modes.local.is_none());
        assert!(modes.reflect.is_none());
        assert!(!modes.blocks_input());
        assert_eq!(
            modes.deferred_maximize,
            DeferredMaximize::PausedUntilRefocus
        );
        // Must NOT immediately re-promote while still focused.
        assert!(!modes.promote_deferred_maximize(true, false));
        // A remote Normal observation while paused must still not un-maximize.
        modes.catalog = None;
        modes.observe(Some(WindowMode::Normal), false);
        assert!(modes.reflect.is_none());

        // Foreground false->true edge re-arms it cleanly.
        modes.rearm_deferred_maximize_on_foreground_edge();
        assert!(modes.promote_deferred_maximize(true, false));

        // Simulate 3 transient host errors (`Busy`, `NotForeground`, `StaleGeometry`) then exhaustion.
        let codes = [
            ErrorCode::Busy,
            ErrorCode::NotForeground,
            ErrorCode::StaleGeometry,
            ErrorCode::Busy,
        ];
        for (i, code) in codes.into_iter().enumerate() {
            let change = modes.local.take().expect("queued maximize attempt");
            modes.wire = Some(50 + i as u64);
            modes.sent_action = Some(WindowModeAction::Maximize);
            modes.sent_from_deferred = change.from_deferred;
            modes.generation = (i + 1) as u64;
            modes
                .reply(
                    &ServerEvent::Error {
                        request_id: RequestId::new(50 + i as u64).unwrap(),
                        attachment: Some(7),
                        error: anyremote_session::Failure {
                            code,
                            message: "transient".into(),
                        },
                    },
                    7,
                )
                .unwrap();
            assert!(modes.reflect.is_none());
            if i < 3 {
                let retry = modes.local.expect("bounded retry scheduled");
                assert!(retry.from_deferred);
                assert_eq!(retry.force_activate, code == ErrorCode::NotForeground);
            } else {
                // Exhausted retries pause until refocus instead of un-maximizing.
                assert!(modes.local.is_none());
                assert!(!modes.blocks_input());
                assert_eq!(
                    modes.deferred_maximize,
                    DeferredMaximize::PausedUntilRefocus
                );
            }
        }

        // Permanent rejection (`InvalidRequest`, e.g. non-maximizable window) DOES reflect Normal.
        modes.rearm_deferred_maximize_on_focus();
        assert!(modes.promote_deferred_maximize(true, false));
        let change = modes.local.take().unwrap();
        modes.wire = Some(60);
        modes.sent_action = Some(WindowModeAction::Maximize);
        modes.sent_from_deferred = change.from_deferred;
        modes.generation = 5;
        modes
            .reply(
                &ServerEvent::Error {
                    request_id: RequestId::new(60).unwrap(),
                    attachment: Some(7),
                    error: anyremote_session::Failure {
                        code: ErrorCode::InvalidRequest,
                        message: "window style does not expose maximize".into(),
                    },
                },
                7,
            )
            .unwrap();
        assert_eq!(modes.reflect, Some(WindowMode::Normal));
        assert_eq!(modes.deferred_maximize, DeferredMaximize::None);
    }

    #[test]
    fn suspend_clears_inflight_mode_wire_and_preserves_deferred_maximize() {
        let mut modes = Modes::default();
        modes.observe(Some(WindowMode::Normal), false);
        modes.defer_local_maximize();
        assert!(modes.promote_deferred_maximize(true, false));
        let change = modes.local.take().unwrap();
        modes.wire = Some(77);
        modes.sent_action = Some(WindowModeAction::Maximize);
        modes.sent_from_deferred = change.from_deferred;
        modes.on_suspend();
        assert!(!modes.in_flight());
        assert!(modes.catalog.is_none());
        assert!(modes.actual.is_none());
        assert_eq!(modes.deferred_maximize, DeferredMaximize::Armed);
    }

    #[test]
    fn pin_local_mode_enforces_decision_1a_across_all_local_and_remote_combinations() {
        // 1. Local Normal vs Remote Maximized -> queues ShowNormal, suppresses reflect(Maximized),
        //    and retries transient host errors without reflecting Maximized.
        let mut modes = Modes::default();
        modes.pin_local_mode(WindowMode::Normal);
        assert_eq!(modes.authoritative_local(), Some(WindowMode::Normal));
        modes.observe(Some(WindowMode::Maximized), true);
        assert!(modes.reflect.is_none());
        assert!(modes.has_pending_local());
        assert_eq!(
            modes.local.map(|c| c.action(modes.actual)),
            Some(WindowModeAction::ShowNormal)
        );
        modes.local.take();
        modes.wire = Some(91);
        modes.sent_action = Some(WindowModeAction::ShowNormal);
        modes.generation = 1;
        modes
            .reply(
                &ServerEvent::Error {
                    request_id: RequestId::new(91).unwrap(),
                    attachment: Some(7),
                    error: anyremote_session::Failure {
                        code: ErrorCode::Busy,
                        message: "busy".into(),
                    },
                },
                7,
            )
            .unwrap();
        assert!(modes.reflect.is_none());
        assert_eq!(modes.local.map(|c| c.current), Some(WindowMode::Normal));

        // 2. Local Normal vs Remote Minimized (previously maximized before minimize) ->
        //    OpenStep::Restore handles waking remote out of Minimized without a duplicate
        //    SetWindowMode, keeps input gated and the pin armed, and then immediately drives
        //    ShowNormal when remote wakes up to Maximized without pulling the local HWND maximized.
        let mut modes = Modes::default();
        modes.pin_local_mode(WindowMode::Normal);
        modes.observe(Some(WindowMode::Minimized), true);
        assert!(modes.reflect.is_none());
        assert!(modes.local.is_none());
        assert!(modes.blocks_input());
        assert_eq!(modes.authoritative_local(), Some(WindowMode::Normal));
        modes.observe(Some(WindowMode::Maximized), false);
        assert!(modes.reflect.is_none());
        assert_eq!(
            modes.local.map(|c| c.action(modes.actual)),
            Some(WindowModeAction::ShowNormal)
        );
        // Once remote confirms Normal, the pin clears cleanly.
        modes.local.take();
        modes.observe(Some(WindowMode::Normal), false);
        assert_eq!(modes.authoritative_local(), None);
        assert!(modes.reflect.is_none());

        // 3. Local Maximized vs Remote Normal or Minimized -> arms DeferredMaximize,
        //    suppresses sending a zoomed client rect while remote is Normal, and never
        //    pulls the local maximized HWND down to Normal.
        for remote in [WindowMode::Normal, WindowMode::Minimized] {
            let mut modes = Modes::default();
            modes.pin_local_mode(WindowMode::Maximized);
            modes.observe(Some(remote), true);
            assert!(modes.reflect.is_none());
            assert_eq!(modes.deferred_maximize, DeferredMaximize::Armed);
            assert!(modes.suppresses_zoomed_viewport());
        }

        // 4. Local Minimized vs Remote Normal/Maximized -> keeps local HWND minimized without
        //    popping it up, and clears the pin when the user explicitly restores locally.
        for remote in [WindowMode::Normal, WindowMode::Maximized] {
            let mut modes = Modes::default();
            modes.pin_local_mode(WindowMode::Minimized);
            modes.observe(Some(remote), true);
            assert!(modes.reflect.is_none());
            assert!(modes.local.is_none());
            assert_eq!(modes.authoritative_local(), Some(WindowMode::Minimized));

            modes.local(WindowMode::Minimized, WindowMode::Normal);
            assert_eq!(modes.authoritative_local(), None);
        }
    }
}
