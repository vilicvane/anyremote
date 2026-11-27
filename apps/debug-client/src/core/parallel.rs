use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ViewAction {
    OpenWindow(u64),
    Select(u64),
    Close(u64),
}

#[derive(Clone, Copy)]
pub(super) struct ViewRequest {
    action: ViewAction,
    generation: u64,
    desktop_revision: u64,
}

impl ClientCore {
    pub(crate) fn view_transition(&self) -> bool {
        self.pending.values().any(|pending| pending.view.is_some())
    }
    pub(crate) fn input_view_changing(&self) -> bool {
        self.pending
            .values()
            .any(|p| match p.view.map(|view| view.action) {
                Some(ViewAction::Select(_)) => true,
                Some(ViewAction::Close(id)) => self.attachment.as_ref().is_some_and(|a| a.id == id),
                _ => false,
            })
    }

    pub(crate) fn accepts_view_frame(
        &self,
        header: &anyremote_session::media::VideoHeader,
    ) -> bool {
        self.remote_allowed()
            && self.retained.get(&header.attachment).is_some_and(|a| {
                Some(a.connection_id) == self.connection_id
                    && header.mapping.matches_target(a.target)
            })
    }

    pub(crate) fn request_view_keyframe(&mut self, attachment: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        ensure!(self.retained.contains_key(&attachment), "view has retired");
        self.control(0, Command::RequestKeyframe { attachment }, now)?;
        Ok(())
    }

    pub(crate) fn request_view(
        &mut self,
        id: u64,
        connection: u64,
        action: ViewAction,
        now: Instant,
    ) -> Result<()> {
        ensure!(id != 0, "view request ID must be nonzero");
        self.submit_view(id, connection, action, now)
    }

    pub(crate) fn request_native_view(&mut self, action: ViewAction, now: Instant) -> Result<()> {
        let connection = self.connection_id.context("remote connection ended")?;
        self.submit_view(0, connection, action, now)
    }

    fn submit_view(
        &mut self,
        id: u64,
        connection: u64,
        action: ViewAction,
        now: Instant,
    ) -> Result<()> {
        self.require_remote()?;
        ensure!(
            self.connection_id == Some(connection),
            "remote connection changed"
        );
        ensure!(!self.duplicate(id), "duplicate view request ID");
        ensure!(
            !self.switching.busy() && !self.view_transition(),
            "another view operation is in progress"
        );
        let generation = self
            .windows_session()
            .context("Windows session grant missing")?
            .generation;
        let command = match action {
            ViewAction::OpenWindow(window_id) => {
                ensure!(
                    Self::has_asset_window(&self.windows, window_id),
                    "APP window is no longer available"
                );
                ensure!(
                    self.retained.len() < 4
                        && self
                            .retained
                            .values()
                            .all(|a| { a.target.window_id().is_some_and(|w| w != window_id) }),
                    "window is already mapped, desktop is mapped, or view limit reached"
                );
                Command::Attach { window_id }
            }
            ViewAction::Select(attachment) | ViewAction::Close(attachment) => {
                ensure!(self.retained.contains_key(&attachment), "view has retired");
                if self.attachment.as_ref().is_some_and(|a| a.id == attachment)
                    && matches!(action, ViewAction::Select(_))
                {
                    self.select_effect(self.retained[&attachment].target.into());
                    self.effects.push(Effect::SelectionResult(id, Ok(())));
                    return Ok(());
                }
                if matches!(action, ViewAction::Select(_))
                    || self.attachment.as_ref().is_some_and(|a| a.id == attachment)
                {
                    self.invalidate()?;
                }
                match action {
                    ViewAction::Select(_) => Command::SelectView { attachment },
                    _ => Command::Detach { attachment },
                }
            }
        };
        let wire = self.control(id, command, now)?;
        self.pending.get_mut(&wire).expect("inserted request").view = Some(ViewRequest {
            action,
            generation,
            desktop_revision: self.input_desktop.context("missing input desktop")?.0,
        });
        Ok(())
    }

    pub(super) fn remember_view(&mut self, attachment: &Attachment) -> Result<()> {
        ensure!(
            self.connection_id == Some(attachment.connection_id),
            "attached view belongs to a different connection"
        );
        ensure!(
            self.retained.len() < 4 && !self.retained.contains_key(&attachment.id),
            "duplicate attachment or view limit exceeded"
        );
        self.retained.insert(attachment.id, attachment.clone());
        self.effects.push(Effect::WindowsChanged);
        Ok(())
    }

    pub(super) fn forget_view(&mut self, id: u64) {
        if self.retained.remove(&id).is_some() {
            self.effects.push(Effect::WindowsChanged);
        }
    }

    pub(super) fn select_retained(&mut self, attachment: u64) -> Result<()> {
        let selected = self
            .retained
            .get(&attachment)
            .context("selected view already retired")?
            .clone();
        self.clear_attachment(false)?;
        self.text_observation = None;
        self.remembered = None;
        self.attachment = Some(selected.clone());
        self.select_effect(selected.target.into());
        self.effects.push(Effect::WindowsChanged);
        Ok(())
    }

    pub(super) fn finish_view(
        &mut self,
        id: u64,
        view: ViewRequest,
        event: &ServerEvent,
    ) -> Result<()> {
        if !self.remote_allowed()
            || self
                .windows_session()
                .is_none_or(|s| s.generation != view.generation)
            || self
                .input_desktop
                .is_none_or(|(r, _)| r != view.desktop_revision)
        {
            self.error(
                id,
                "view_retired",
                "Windows session authority changed during view operation",
            );
            return Ok(());
        }
        match (view.action, event) {
            (
                ViewAction::OpenWindow(window_id),
                ServerEvent::Attached {
                    attachment,
                    view: ViewInfo::Window(window),
                    selected,
                    ..
                },
            ) if attachment.target.window_id() == Some(window_id)
                && window.window_id == window_id =>
            {
                self.remember_view(attachment)?;
                self.update_window(window);
                if *selected {
                    self.select_retained(attachment.id)?;
                }
            }
            (ViewAction::Select(expected), ServerEvent::ViewSelected { attachment, .. })
                if expected == *attachment =>
            {
                self.select_retained(*attachment)?;
            }
            (ViewAction::Close(expected), ServerEvent::Detached { attachment, .. })
                if expected == *attachment =>
            {
                self.forget_view(*attachment);
                if self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.id == *attachment)
                {
                    self.clear_attachment(true)?;
                    self.text_observation = None;
                    self.remembered = None;
                }
            }
            (_, ServerEvent::Error { error, .. }) => {
                self.reject_view(id, error);
                self.log(json!({"event":"error","id":id,"code":"view_request","message":error.message,"remote_code":error.code}));
                return Ok(());
            }
            _ => {
                self.error(id, "view_reply", "invalid view operation reply");
                return self.disconnect(0);
            }
        }
        self.log(json!({"event":"reply","id":id,"message":event.diagnostic()}));
        self.effects.push(Effect::SelectionResult(id, Ok(())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::media::ViewMapping;

    fn opened(core: &mut ClientCore, window_id: u64, attachment_id: u64, selected: bool) {
        let mut window = crate::test_support::window(false, 1);
        window.window_id = window_id;
        core.update_window(&window);
        let now = Instant::now();
        core.request_view(window_id, 1, ViewAction::OpenWindow(window_id), now)
            .unwrap();
        let event = ServerEvent::Attached {
            request_id: RequestId::new(core.wire).unwrap(),
            attachment: Attachment {
                id: attachment_id,
                connection_id: 1,
                target: ViewTarget::Window {
                    app_id: window.app_id,
                    window_id,
                },
            },
            view: ViewInfo::Window(window),
            selected,
        };
        core.server(event, now).unwrap();
        assert!(
            core.take_effects()
                .iter()
                .any(|e| matches!(e, Effect::SelectionResult(id, Ok(())) if *id == window_id))
        );
    }

    #[test]
    fn closed_sources_stop_accepting_parked_video_before_retirement_arrives() {
        for event in [
            ServerEvent::WindowClosed { window_id: 21 },
            ServerEvent::AppClosed { app_id: 1 },
        ] {
            let mut core = super::super::tests::active();
            core.attachment = None;
            opened(&mut core, 20, 10, true);
            opened(&mut core, 21, 11, false);
            let mut header = crate::test_support::header(1, 1);
            header.attachment = 11;
            let ViewMapping::Window { window_id, .. } = &mut header.mapping else {
                unreachable!()
            };
            *window_id = 21;
            assert!(core.accepts_view_frame(&header));
            core.server(event, Instant::now()).unwrap();
            assert!(!core.accepts_view_frame(&header));
            assert!(core.request_view_keyframe(11, Instant::now()).is_err());
        }
    }

    #[test]
    fn second_app_retains_live_pixels_and_selection_waits_for_correlated_ack() {
        let mut core = super::super::tests::active();
        core.attachment = None;
        opened(&mut core, 20, 10, true);
        opened(&mut core, 21, 11, false);
        let first = crate::test_support::header(1, 1);
        let mut second = first.clone();
        second.attachment = 11;
        if let ViewMapping::Window { window_id, .. } = &mut second.mapping {
            *window_id = 21;
        }
        assert!(core.accepts_view_frame(&first));
        assert!(core.accepts_view_frame(&second));
        let now = Instant::now();
        assert!(
            core.request_view(31, 2, ViewAction::Select(11), now)
                .is_err()
        );
        core.request_view(31, 1, ViewAction::Select(11), now)
            .unwrap();
        assert!(core.input_view_changing());
        assert_eq!(core.attachment.as_ref().unwrap().id, 10);
        core.server(
            ServerEvent::ViewSelected {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: 11,
            },
            now,
        )
        .unwrap();
        assert_eq!(core.attachment.as_ref().unwrap().id, 11);
        assert!(!core.input.synchronized());
        assert!(core.accepts_view_frame(&first));
        core.request_view_keyframe(10, now).unwrap();
        core.request_view(32, 1, ViewAction::Close(10), now)
            .unwrap();
        core.server(
            ServerEvent::Detached {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: 10,
                cleanup: CleanupResult::Complete,
            },
            now,
        )
        .unwrap();
        assert_eq!(core.attachment.as_ref().unwrap().id, 11);
        assert!(!core.accepts_view_frame(&first));
        core.on_disconnected("session ended").unwrap();
        assert!(core.retained.is_empty());
        assert!(!core.accepts_view_frame(&second));
    }

    #[test]
    fn pending_or_denied_selection_keeps_old_owner_and_parked_view() {
        let mut core = super::super::tests::active();
        core.attachment = None;
        opened(&mut core, 20, 10, true);
        opened(&mut core, 21, 11, false);
        let now = Instant::now();
        core.request_view(33, 1, ViewAction::Select(11), now)
            .unwrap();
        core.server(
            ServerEvent::Error {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: Some(11),
                error: anyremote_session::Failure {
                    code: anyremote_session::ErrorCode::CleanupPending,
                    message: "cleanup pending".into(),
                },
            },
            now,
        )
        .unwrap();
        let effects = core.take_effects();
        assert!(effects.iter().any(
            |effect| matches!(effect, Effect::SelectionResult(33, Err(message))
            if message == "远端尚未完成上一次窗口操作，请稍后重试。")
        ));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Log(value)
            if value["message"] == "cleanup pending" && value["remote_code"] == "CleanupPending"))
        );
        assert_eq!(core.retained.len(), 2);
        assert_eq!(core.attachment.as_ref().unwrap().id, 10);
        assert!(!core.input_view_changing());

        core.request_view(34, 1, ViewAction::Select(11), now)
            .unwrap();
        core.server(
            ServerEvent::ViewSelected {
                request_id: RequestId::new(core.wire).unwrap(),
                attachment: 11,
            },
            now,
        )
        .unwrap();
        assert_eq!(core.attachment.as_ref().unwrap().id, 11);
    }
}
