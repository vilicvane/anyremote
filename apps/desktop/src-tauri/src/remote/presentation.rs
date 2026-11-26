use super::{Attempt, EmbeddedDirectory, RemoteSession, launch::Grant};
use anyremote_debug_client::WindowPresentation;
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::{OwnedMutexGuard, watch};

/// A local launcher completion, valid only for the viewport that actually presented.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PresentedWindow {
    pub(crate) window_id: String,
    pub(crate) attachment: u64,
    generation: u64,
}

impl PresentedWindow {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

struct Frame {
    window: u64,
    generation: u64,
    state: WindowPresentation,
}

struct Opening {
    window: u64,
    attachment: Option<u64>,
    created: bool,
    grant: Option<Grant>,
    failure: Option<String>,
    changed: watch::Sender<()>,
}

impl Opening {
    fn owned_attachment(&self, state: &super::Observation, session: (u64, u64)) -> Option<u64> {
        self.attachment.filter(|&id| {
            self.created
                && state.allowed
                && state.connection == Some(session)
                && self.grant.is_none_or(|grant| grant == state.launch.grant)
                && state.attachments.iter().any(|a| {
                    a.id == id
                        && a.connection_id == session.1
                        && a.target.window_id() == Some(self.window)
                })
        })
    }

    fn fail(&mut self, error: impl Into<String>) {
        if self.failure.is_none() {
            self.failure = Some(error.into());
            self.changed.send_replace(());
        }
    }
}

#[derive(Default)]
pub(super) struct Observation {
    frames: BTreeMap<u64, Frame>,
    opening: Option<Opening>,
}

impl Observation {
    fn begin(
        &mut self,
        window: u64,
        attachment: Option<u64>,
        grant: Option<Grant>,
    ) -> watch::Receiver<()> {
        let (changed, rx) = watch::channel(());
        self.opening = Some(Opening {
            window,
            attachment,
            created: false,
            grant,
            failure: None,
            changed,
        });
        rx
    }

    pub(super) fn creating(&mut self, window: u64) {
        if let Some(open) = self
            .opening
            .as_mut()
            .filter(|o| o.window == window && o.attachment.is_none())
        {
            open.created = true;
        }
    }

    pub(super) fn invalidate(&mut self, reason: &str) {
        self.frames.clear();
        if let Some(open) = self.opening.as_mut() {
            open.created = false;
            open.fail(reason);
        }
    }

    pub(super) fn directory(
        &mut self,
        source: &EmbeddedDirectory,
        connection_changed: bool,
        grant: Grant,
    ) {
        if connection_changed || !source.connected || !source.remote_allowed {
            self.invalidate("远端连接或授权已变化。");
            return;
        }
        let find = |window| {
            source
                .attachments
                .iter()
                .find(|a| {
                    Some(a.connection_id) == source.connection_id
                        && a.target.window_id() == Some(window)
                })
                .map(|a| a.id)
        };
        self.frames
            .retain(|attachment, frame| match find(frame.window) {
                Some(id) => id == *attachment,
                // Initialization may announce its viewport before publishing the
                // attachment directory. Only the directory can bind a launch to it.
                None => self
                    .opening
                    .as_ref()
                    .is_some_and(|o| o.attachment.is_none() && o.window == frame.window),
            });
        if let Some(open) = self.opening.as_mut() {
            if open.grant.is_some_and(|g| g != grant) {
                open.created = false;
                open.fail("远端启动授权已变化。");
            } else if !source.windows.iter().any(|w| {
                w.window_id == open.window
                    && w.role == anyremote_session::WindowRole::Independent
                    && (w.visible || w.minimized)
            }) {
                open.fail("远端窗口已关闭或不可用。");
            } else if let Some(bound) = open.attachment {
                if find(open.window) != Some(bound) {
                    open.fail("远端窗口映射已关闭。");
                }
            } else {
                open.attachment = find(open.window);
                if let Some(frame) = open.attachment.and_then(|id| self.frames.get(&id))
                    && let WindowPresentation::Failed(reason) = &frame.state
                {
                    open.fail(format!("远端窗口未能显示画面：{reason}"));
                }
            }
            open.changed.send_replace(());
        }
    }

    pub(super) fn event(
        &mut self,
        window: u64,
        attachment: u64,
        generation: u64,
        state: WindowPresentation,
        admitted: bool,
    ) {
        let open = self
            .opening
            .as_mut()
            .filter(|o| o.window == window && o.attachment.is_none_or(|id| id == attachment));
        if !admitted
            && !open
                .as_ref()
                .is_some_and(|o| o.attachment.is_none() && o.failure.is_none())
        {
            return;
        }
        if self.frames.get(&attachment).is_some_and(|f| {
            f.window != window
                || f.generation > generation
                || (f.generation == generation
                    && (f.state == state
                        || matches!(f.state, WindowPresentation::Failed(_))
                        || matches!(
                            (&f.state, &state),
                            (
                                WindowPresentation::Ready { .. },
                                WindowPresentation::Pending
                            )
                        )))
        }) {
            return;
        }
        if let Some(open) = open.filter(|o| o.attachment == Some(attachment)) {
            if let WindowPresentation::Failed(reason) = &state {
                open.fail(format!("远端窗口未能显示画面：{reason}"));
            }
            open.changed.send_replace(());
        }
        self.frames.insert(
            attachment,
            Frame {
                window,
                generation,
                state,
            },
        );
    }

    fn ready(&self, window: u64, attachment: u64) -> Option<u64> {
        self.frames.get(&attachment).and_then(|frame| {
            (frame.window == window && matches!(frame.state, WindowPresentation::Ready { .. }))
                .then_some(frame.generation)
        })
    }

    fn result(&self, selected: Option<u64>) -> Option<Result<(u64, u64), String>> {
        let open = self.opening.as_ref()?;
        if let Some(error) = &open.failure {
            return Some(Err(error.clone()));
        }
        let attachment = open.attachment.filter(|id| selected == Some(*id))?;
        if let Some(frame) = self.frames.get(&attachment)
            && let WindowPresentation::Failed(reason) = &frame.state
        {
            return Some(Err(format!("远端窗口未能显示画面：{reason}")));
        }
        self.ready(open.window, attachment)
            .map(|generation| Ok((attachment, generation)))
    }
}

impl RemoteSession {
    pub(crate) async fn focus_presented(
        &self,
        presented: &PresentedWindow,
        guard: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), String> {
        if !self.is_presented(presented) {
            return Err("窗口画面已变化。".into());
        }
        let (_, local) = Attempt::split(&presented.window_id).ok_or("远端窗口已变化。")?;
        let (session, window) = self.mapping_target(local, "w")?;
        self.mapping_step(session, None, |client, id| {
            client.focus_presented(
                id,
                session.1,
                window,
                presented.attachment,
                presented.generation(),
                guard,
            )
        })
        .await
    }
    pub(crate) fn is_presented(&self, presented: &PresentedWindow) -> bool {
        let state = self.observer.observed.lock().unwrap();
        let Some((session, connection)) = state.connection.filter(|_| state.allowed) else {
            return false;
        };
        let Some(frame) = state.presentation.frames.get(&presented.attachment) else {
            return false;
        };
        state.selected == Some(presented.attachment)
            && self.attempt().window(session, connection, frame.window) == presented.window_id
            && state.presentation.ready(frame.window, presented.attachment)
                == Some(presented.generation)
    }

    pub(super) async fn open_target(
        &self,
        operation: OwnedMutexGuard<()>,
        session: (u64, u64),
        window: u64,
        grant: Option<Grant>,
    ) -> Result<PresentedWindow, String> {
        let this = self.clone();
        // A WebView can disappear while Attach is on the wire. Keep ownership
        // of the serialized transaction through its response and any cleanup.
        tokio::spawn(async move {
            let _operation = operation;
            this.present_target(session, window, grant).await
        })
        .await
        .map_err(|_| "窗口映射操作已中断。".to_owned())?
    }

    async fn present_target(
        &self,
        session: (u64, u64),
        window: u64,
        grant: Option<Grant>,
    ) -> Result<PresentedWindow, String> {
        let mut changed = {
            let mut state = self.observer.observed.lock().unwrap();
            if state.connection != Some(session)
                || !state.allowed
                || grant.is_some_and(|g| g != state.launch.grant)
            {
                return Err("远端会话或授权已变化。".into());
            }
            let attachment = state
                .attachments
                .iter()
                .find(|a| a.connection_id == session.1 && a.target.window_id() == Some(window))
                .map(|a| a.id);
            state.presentation.begin(window, attachment, grant)
        };
        let result = match self.select_window_target(session, window, grant).await {
            Err(error) => Err(error),
            Ok(()) => {
                // The SDK bounds control requests separately. An attachment may
                // still never produce a frame, e.g. a stopped source renderer.
                tokio::time::timeout(Duration::from_secs(12), async {
                    loop {
                        {
                            let state = self.observer.observed.lock().unwrap();
                            if let Some(result) = state.presentation.result(state.selected) {
                                break result;
                            }
                        }
                        changed
                            .changed()
                            .await
                            .map_err(|_| "Windows Remote 已关闭。".to_owned())?;
                    }
                })
                .await
                .unwrap_or_else(|_| Err("等待远端窗口首帧超时。".to_owned()))
            }
        };
        let (result, cleanup) = {
            let mut state = self.observer.observed.lock().unwrap();
            let Some(open) = state.presentation.opening.take() else {
                return Err("Windows Remote 已关闭。".into());
            };
            let cleanup = open.owned_attachment(&state, session);
            let result = open.failure.map_or(result, Err);
            let cleanup = cleanup.filter(|_| result.is_err());
            (result, cleanup)
        };
        if let Some(attachment) = cleanup {
            // Only detach this invocation's new view. Both the source process
            // and previously open local views belong to the user.
            if let Err(error) = self
                .mapping_step(session, grant, |client, id| {
                    client.close_view(id, session.1, attachment)
                })
                .await
            {
                diagnostic!("Cannot release the failed window attachment {attachment}: {error}");
                if let Err(reason) = &result
                    && self.window_attachment(session.1, window) == Some(attachment)
                {
                    return Err(format!("{reason} 未能关闭本次映射。"));
                }
            }
        }
        result.map(|(attachment, generation)| PresentedWindow {
            window_id: self.attempt().window(session.0, session.1, window),
            attachment,
            generation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::source;

    #[test]
    fn delayed_ready_from_a_previous_connection_cannot_activate_a_reused_window_or_attachment() {
        use crate::remote::{EmbeddedEvent, RemoteConfig};
        let config = RemoteConfig::profile(
            "test".into(),
            "Test".into(),
            "127.0.0.1:1".parse().unwrap(),
            Default::default(),
        );
        let remote = RemoteSession::new(config, Attempt(3), |_| {}, |_, _| {});
        let first = source();
        let window = first.windows[0].window_id;
        let event = |connection, generation, state| EmbeddedEvent::WindowPresentation {
            session_id: 11,
            connection_id: connection,
            attachment: 7,
            window_id: window,
            generation,
            state,
        };
        remote
            .observer
            .event(EmbeddedEvent::Directory(Box::new(first)));
        let presented = PresentedWindow {
            window_id: Attempt(3).window(11, 21, window),
            attachment: 7,
            generation: 8,
        };
        remote
            .observer
            .event(event(21, 8, WindowPresentation::Ready { mapping_id: 3 }));
        assert!(remote.is_presented(&presented));
        remote
            .observer
            .event(event(21, 9, WindowPresentation::Pending));
        assert!(!remote.is_presented(&presented));
        let mut next = source();
        next.connection_id = Some(22);
        next.attachments[0].connection_id = 22;
        remote
            .observer
            .event(EmbeddedEvent::Directory(Box::new(next)));
        let new = PresentedWindow {
            window_id: Attempt(3).window(11, 22, window),
            ..presented.clone()
        };
        remote
            .observer
            .event(event(21, 8, WindowPresentation::Ready { mapping_id: 3 }));
        assert!(!remote.is_presented(&new));
        remote
            .observer
            .event(event(22, 8, WindowPresentation::Ready { mapping_id: 1 }));
        assert!(remote.is_presented(&new));
        assert!(!remote.is_presented(&presented));
    }

    #[test]
    fn only_current_selected_attachment_and_viewport_can_complete_an_open() {
        let mut frames = Observation::default();
        let source = source();
        let w = source.windows[0].window_id;
        let _watch = frames.begin(w, None, None);
        frames.event(w, 6, 80, WindowPresentation::Ready { mapping_id: 1 }, false);
        frames.event(w, 7, 1, WindowPresentation::Pending, false);
        assert!(frames.result(Some(6)).is_none());
        frames.directory(&source, false, Grant::from_directory(&source));
        assert!(frames.result(Some(7)).is_none());
        frames.event(w, 6, 81, WindowPresentation::Failed("old".into()), false);
        frames.event(
            w - 1,
            7,
            99,
            WindowPresentation::Ready { mapping_id: 1 },
            false,
        );
        frames.event(w, 7, 2, WindowPresentation::Pending, true);
        frames.event(w, 7, 1, WindowPresentation::Ready { mapping_id: 1 }, true);
        assert!(frames.result(Some(7)).is_none());
        frames.event(w, 7, 2, WindowPresentation::Ready { mapping_id: 2 }, true);
        assert!(frames.result(None).is_none());
        assert_eq!(frames.result(Some(7)), Some(Ok((7, 2))));
        // A new open / refocus can see an earlier real frame without waiting
        // for another update from a static window.
        frames.opening.take();
        let _again = frames.begin(w, Some(7), None);
        assert_eq!(frames.result(Some(7)), Some(Ok((7, 2))));
    }

    #[test]
    fn first_correlated_failure_survives_retirement_and_rejects_late_frames() {
        let mut source = source();
        let w = source.windows[0].window_id;
        let mut frames = Observation::default();
        let _watch = frames.begin(w, None, None);
        frames.directory(&source, false, Grant::from_directory(&source));
        frames.event(
            w,
            7,
            1,
            WindowPresentation::Failed("viewport declined".into()),
            true,
        );
        source.attachments.clear();
        frames.directory(&source, false, Grant::from_directory(&source));
        frames.event(w, 7, 1, WindowPresentation::Ready { mapping_id: 2 }, false);
        assert!(
            frames
                .result(None)
                .unwrap()
                .unwrap_err()
                .contains("viewport declined")
        );
        assert_eq!(frames.ready(w, 7), None);
        frames.invalidate("connection ended");
        assert_eq!(frames.ready(w, 7), None);
    }

    #[test]
    fn refocusing_a_retained_view_can_render_a_new_viewport_after_an_older_failure() {
        let source = source();
        let window = source.windows[0].window_id;
        let mut frames = Observation::default();
        frames.event(
            window,
            7,
            1,
            WindowPresentation::Failed("old viewport".into()),
            true,
        );
        let _watch = frames.begin(window, Some(7), None);
        frames.directory(&source, false, Grant::from_directory(&source));
        frames.event(window, 7, 2, WindowPresentation::Pending, true);
        assert!(frames.result(Some(7)).is_none());
        frames.event(
            window,
            7,
            2,
            WindowPresentation::Ready { mapping_id: 4 },
            true,
        );
        assert_eq!(frames.result(Some(7)), Some(Ok((7, 2))));
    }

    #[test]
    fn a_revoked_grant_or_disappearing_window_cannot_complete_with_cached_pixels() {
        let mut source = source();
        let w = source.windows[0].window_id;
        let mut frames = Observation::default();
        frames.event(w, 7, 1, WindowPresentation::Ready { mapping_id: 1 }, true);
        let _watch = frames.begin(w, Some(7), Some(Grant::from_directory(&source)));
        source.input_desktop = Some((88, anyremote_session::InputDesktopState::DefaultActive));
        frames.directory(&source, false, Grant::from_directory(&source));
        assert!(frames.result(Some(7)).unwrap().is_err());
        let _watch = frames.begin(w, Some(7), None);
        source.windows.clear();
        frames.directory(&source, false, Grant::from_directory(&source));
        assert!(frames.result(Some(7)).unwrap().is_err());
        source.remote_allowed = false;
        frames.directory(&source, false, Grant::from_directory(&source));
        assert_eq!(frames.ready(w, 7), None);
    }

    #[test]
    fn cleanup_owns_only_the_new_live_attachment_on_its_original_connection() {
        let source = source();
        let w = source.windows[0].window_id;
        let mut state = super::super::Observation {
            connection: Some((11, 21)),
            allowed: true,
            attachments: source.attachments.clone(),
            ..Default::default()
        };
        let _watch = state.presentation.begin(w, Some(7), None);
        assert_eq!(
            state
                .presentation
                .opening
                .as_ref()
                .unwrap()
                .owned_attachment(&state, (11, 21)),
            None
        );
        let _watch = state.presentation.begin(w, None, None);
        state.presentation.creating(w);
        state
            .presentation
            .directory(&source, false, Grant::from_directory(&source));
        let ours = state.presentation.opening.take().unwrap();
        assert_eq!(ours.owned_attachment(&state, (11, 21)), Some(7));
        assert_eq!(ours.owned_attachment(&state, (11, 22)), None);
        state.attachments[0].id = 8;
        assert_eq!(ours.owned_attachment(&state, (11, 21)), None);
    }
}
