//! Reopen only the previous sources after an ordinary-desktop interruption.
//! A fresh local Windows grant, transport connection or source ID cancels the
//! plan. Nothing here stores input, text contexts or microphone permissions.
use crate::{
    attachment_switch::SelectionTarget,
    core::{ClientCore, ViewAction},
};
use anyremote_session::{
    Attachment, RetirementReason, ServerEvent, ViewTarget, WindowsSessionState,
};
use std::{collections::VecDeque, time::Instant};

#[derive(Clone, Copy)]
pub(crate) struct WindowPosition {
    pub bounds: [i32; 4],
    pub frame: Option<anyremote_session::WindowFrame>,
    pub maximized: bool,
    pub minimized: bool,
}

struct Saved {
    old: Attachment,
    position: Option<WindowPosition>,
    retired: bool,
}

fn same_resume_target(a: ViewTarget, b: ViewTarget) -> bool {
    match (a, b) {
        (ViewTarget::Window { window_id: a, .. }, ViewTarget::Window { window_id: b, .. }) => {
            a == b
        }
        (ViewTarget::Desktop { display_id: a }, ViewTarget::Desktop { display_id: b }) => a == b,
        _ => false,
    }
}

#[derive(Default)]
pub(crate) struct DesktopResume {
    session: Option<(u64, u64, String)>,
    saved: VecDeque<Saved>,
    opening: Option<Saved>,
}

impl DesktopResume {
    pub fn has_pending(&self) -> bool {
        self.opening.is_some() || !self.saved.is_empty()
    }

    pub fn apply_view_action(&mut self, action: ViewAction, core: &ClientCore) {
        match action {
            ViewAction::OpenWindow(window_id) => {
                self.saved.retain(|s| {
                    !matches!(s.old.target, ViewTarget::Desktop { .. })
                        && s.old.target.window_id() != Some(window_id)
                });
            }
            ViewAction::Select(_) => {
                self.saved
                    .retain(|s| !matches!(s.old.target, ViewTarget::Desktop { .. }));
            }
            ViewAction::Close(attachment) => {
                let window_id = core
                    .retained
                    .get(&attachment)
                    .and_then(|a| a.target.window_id());
                self.saved.retain(|s| {
                    s.old.id != attachment
                        && (window_id.is_none() || s.old.target.window_id() != window_id)
                });
            }
        }
        if self.saved.is_empty() && self.opening.is_none() {
            *self = Self::default();
        }
    }

    pub fn observe(
        &mut self,
        core: &ClientCore,
        event: &ServerEvent,
        position: impl Fn(u64) -> Option<WindowPosition>,
    ) {
        match event {
            ServerEvent::InputDesktopChanged { revision, .. }
                if core.input_desktop.is_some_and(|(old, _)| *revision > old) =>
            {
                if !core.remote_allowed() {
                    return;
                }
                let Some(grant) = core.windows_session() else {
                    return;
                };
                let Some(connection) = core.connection_id else {
                    return;
                };
                let session = (connection, grant.generation, grant.session_identity.clone());
                // A second interruption may happen midway through a restore.
                // Keep the remaining retired sources, but require new retirement
                // evidence for every attachment that actually reopened.
                if self.session.as_ref() != Some(&session) {
                    *self = Self::default();
                    if core.switching.busy() || core.view_transition() {
                        return;
                    }
                }
                self.session = Some(session);
                if let Some(in_flight) = self.opening.take() {
                    // The original attachment was already retired. A grant-wide
                    // Ready barrier also drains a new Attach racing this switch.
                    // An acknowledged replacement below gets its own retirement.
                    self.saved.push_front(in_flight);
                }
                for a in core.retained.values() {
                    self.saved
                        .retain(|saved| !same_resume_target(saved.old.target, a.target));
                    let saved = Saved {
                        old: a.clone(),
                        position: position(a.id),
                        retired: false,
                    };
                    if core
                        .attachment
                        .as_ref()
                        .is_some_and(|selected| selected.id == a.id)
                    {
                        self.saved.push_front(saved);
                    } else {
                        self.saved.push_back(saved);
                    }
                }
            }
            ServerEvent::AttachmentRetired {
                attachment, reason, ..
            } => {
                if let Some(saved) = self.saved.iter_mut().find(|s| s.old.id == *attachment) {
                    if matches!(reason, RetirementReason::Failure(f) if f.code == anyremote_session::ErrorCode::SessionUnavailable)
                    {
                        // InputDesktopReady separately confirms completion of ALL
                        // native cleanup, including a previously pending retirement.
                        saved.retired = true;
                    } else {
                        self.saved.retain(|s| s.old.id != *attachment);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn placement(&self, target: ViewTarget) -> Option<WindowPosition> {
        self.opening
            .as_ref()
            .filter(|saved| same_resume_target(saved.old.target, target))?
            .position
    }

    pub fn is_reopening(&self, target: ViewTarget) -> bool {
        self.opening
            .as_ref()
            .is_some_and(|s| same_resume_target(s.old.target, target))
    }

    /// Called after the GUI has reconciled the preceding reply. One request at
    /// a time shares the same correlated protocol path as an explicit open.
    pub fn advance(&mut self, core: &mut ClientCore, viewport_pending: bool) -> anyhow::Result<()> {
        let Some((connection, generation, identity)) = &self.session else {
            return Ok(());
        };
        if core.connection_id != Some(*connection)
            || !core.windows_session().is_some_and(|s| {
                s.generation == *generation
                    && s.session_identity == *identity
                    && s.state == WindowsSessionState::RemoteAllowed
            })
        {
            *self = Self::default();
            return Ok(());
        }
        if !core.remote_allowed()
            || core.switching.busy()
            || core.view_transition()
            || viewport_pending
            || self.saved.iter().any(|s| !s.retired)
        {
            return Ok(());
        }
        self.opening = None;
        while let Some(saved) = self.saved.pop_front() {
            let target = saved.old.target;
            if core
                .retained
                .values()
                .any(|view| same_resume_target(view.target, target))
            {
                continue;
            }
            let now = Instant::now();
            match target {
                ViewTarget::Window { window_id, .. }
                    if !core.is_desktop()
                        && core.retained.len() < crate::core::MAX_WINDOW_VIEWS
                        && core.windows.iter().any(|w| {
                            w.window_id == window_id
                                && w.role == anyremote_session::WindowRole::Independent
                                && (w.visible || w.minimized)
                        }) =>
                {
                    core.request_native_view(ViewAction::OpenWindow(window_id), now)?;
                }
                ViewTarget::Desktop { display_id }
                    if core.displays.iter().any(|d| d.display_id == display_id) =>
                {
                    core.select_target(0, Some(SelectionTarget::Desktop(display_id)), now)?;
                }
                _ => continue,
            }
            self.opening = Some(saved);
            return Ok(());
        }
        *self = Self::default();
        Ok(())
    }
}
