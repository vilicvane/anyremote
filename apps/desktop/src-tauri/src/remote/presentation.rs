use super::{Attempt, EmbeddedDirectory, RemoteSession, launch::Grant};
use anyremote_debug_client::WindowPresentation;
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::{OwnedMutexGuard, watch};

/// A local launcher completion, valid only for the viewport that actually presented.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PresentedView {
    pub(crate) target_id: String,
    attachment: u64,
    grant: Grant,
    generation: u64,
}

/// Native IDs have separate namespaces; a display and a window may share an ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Target {
    Window(u64),
    Display(u64),
}

impl Target {
    pub(super) fn token(self, attempt: Attempt, session: u64, connection: u64) -> String {
        match self {
            Self::Window(id) => attempt.window(session, connection, id),
            Self::Display(id) => attempt.bind(format_args!("d-{session}-{connection}-{id}")),
        }
    }

    pub(super) fn matches(self, target: anyremote_session::ViewTarget) -> bool {
        match self {
            Self::Window(id) => target.window_id() == Some(id),
            Self::Display(display_id) => {
                target == anyremote_session::ViewTarget::Desktop { display_id }
            }
        }
    }

    fn available(self, source: &EmbeddedDirectory) -> bool {
        match self {
            Self::Window(id) => source.windows.iter().any(|w| {
                w.window_id == id
                    && w.role == anyremote_session::WindowRole::Independent
                    && (w.visible || w.minimized)
            }),
            Self::Display(id) => source.displays.iter().any(|d| d.display_id == id),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Window(_) => "远端窗口",
            Self::Display(_) => "远端桌面",
        }
    }
}

pub(super) struct Frame {
    pub(super) target: Target,
    pub(super) generation: u64,
    pub(super) last_ready_generation: Option<u64>,
    pub(super) display_revision: Option<u64>,
    pub(super) state: WindowPresentation,
}

impl Frame {
    fn current(&self, revisions: &BTreeMap<u64, u64>) -> bool {
        match self.target {
            Target::Window(_) => true,
            Target::Display(id) => revisions
                .get(&id)
                .is_some_and(|rev| Some(*rev) == self.display_revision),
        }
    }
}

struct Opening {
    target: Target,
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
                    a.id == id && a.connection_id == session.1 && self.target.matches(a.target)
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
    display_revisions: BTreeMap<u64, u64>,
    opening: Option<Opening>,
}

impl Observation {
    fn begin(
        &mut self,
        target: Target,
        attachment: Option<u64>,
        grant: Option<Grant>,
    ) -> watch::Receiver<()> {
        let (changed, rx) = watch::channel(());
        self.opening = Some(Opening {
            target,
            attachment,
            created: false,
            grant,
            failure: None,
            changed,
        });
        rx
    }

    pub(super) fn creating(&mut self, target: Target) {
        if let Some(open) = self
            .opening
            .as_mut()
            .filter(|o| o.target == target && o.attachment.is_none())
        {
            open.created = true;
        }
    }

    pub(super) fn invalidate(&mut self, reason: &str) {
        self.frames.clear();
        self.display_revisions.clear();
        if let Some(open) = self.opening.as_mut() {
            open.created = false;
            open.fail(reason);
        }
    }

    pub(super) fn directory(
        &mut self,
        source: &EmbeddedDirectory,
        previous_selection: Option<u64>,
        authority_changed: bool,
        grant: Grant,
    ) {
        if authority_changed || !source.connected || !source.remote_allowed {
            self.invalidate("远端连接或授权已变化。");
            if !source.connected || !source.remote_allowed {
                return;
            }
        }
        self.display_revisions = source
            .displays
            .iter()
            .map(|d| (d.display_id, d.revision))
            .collect();
        let find = |target: Target| {
            source
                .attachments
                .iter()
                .find(|a| Some(a.connection_id) == source.connection_id && target.matches(a.target))
                .map(|a| a.id)
        };
        self.frames
            .retain(|attachment, frame| match find(frame.target) {
                Some(id) => id == *attachment,
                // Initialization may announce its viewport before publishing the
                // attachment directory. Only the directory can bind a launch to it.
                None => self
                    .opening
                    .as_ref()
                    .is_some_and(|o| o.attachment.is_none() && o.target == frame.target),
            });
        if let Some(open) = self.opening.as_mut() {
            if open.grant.is_some_and(|g| g != grant) {
                open.created = false;
                open.fail("远端启动授权已变化。");
            } else if !open.target.available(source) {
                open.fail(format!("{}已关闭或不可用。", open.target.label()));
            } else if let Some(bound) = open.attachment {
                if find(open.target) != Some(bound) {
                    open.fail(format!("{}映射已关闭。", open.target.label()));
                } else if previous_selection == Some(bound)
                    && source.selected_attachment != previous_selection
                {
                    open.fail("已切换到其他映射。");
                }
            } else {
                open.attachment = find(open.target);
                if let Some(frame) = open.attachment.and_then(|id| self.frames.get(&id))
                    && frame.target == open.target
                    && frame.current(&self.display_revisions)
                    && let WindowPresentation::Failed(reason) = &frame.state
                {
                    open.fail(format!("{}未能显示画面：{reason}", open.target.label()));
                }
            }
            open.changed.send_replace(());
        }
    }

    pub(super) fn event(&mut self, attachment: u64, mut frame: Frame, admitted: bool) {
        let target = frame.target;
        if let Target::Display(display) = target
            && self
                .display_revisions
                .get(&display)
                .is_none_or(|current| frame.display_revision < Some(*current))
        {
            return;
        }
        let open = self
            .opening
            .as_mut()
            .filter(|o| o.target == target && o.attachment.is_none_or(|id| id == attachment));
        if !admitted
            && !open
                .as_ref()
                .is_some_and(|o| o.attachment.is_none() && o.failure.is_none())
        {
            return;
        }
        if self.frames.get(&attachment).is_some_and(|f| {
            f.target != target
                || f.generation > frame.generation
                || (f.generation == frame.generation
                    && (f.state == frame.state
                        || matches!(f.state, WindowPresentation::Failed(_))
                        || matches!(
                            (&f.state, &frame.state),
                            (
                                WindowPresentation::Ready { .. },
                                WindowPresentation::Pending
                            )
                        )))
        }) {
            return;
        }
        let prev_ready = self
            .frames
            .get(&attachment)
            .filter(|f| f.target == target && f.display_revision == frame.display_revision)
            .and_then(|f| f.last_ready_generation);
        frame.last_ready_generation = match frame.state {
            WindowPresentation::Ready { .. } => Some(frame.generation),
            WindowPresentation::Pending => prev_ready,
            WindowPresentation::Failed(_) => None,
        };
        if let Some(open) = open.filter(|o| o.attachment == Some(attachment)) {
            if frame.current(&self.display_revisions)
                && let WindowPresentation::Failed(reason) = &frame.state
            {
                open.fail(format!("{}未能显示画面：{reason}", open.target.label()));
            }
            open.changed.send_replace(());
        }
        self.frames.insert(attachment, frame);
    }

    fn ready(&self, target: Target, attachment: u64) -> Option<u64> {
        self.frames.get(&attachment).and_then(|frame| {
            (frame.target == target
                && frame.current(&self.display_revisions)
                && matches!(frame.state, WindowPresentation::Ready { .. }))
            .then_some(frame.generation)
        })
    }

    fn focusable(&self, target: Target, attachment: u64, generation: u64) -> bool {
        match target {
            Target::Window(_) => self.frames.get(&attachment).is_some_and(|frame| {
                frame.target == target
                    && !matches!(frame.state, WindowPresentation::Failed(_))
                    && frame
                        .last_ready_generation
                        .is_some_and(|ready| ready >= generation)
            }),
            Target::Display(_) => self.ready(target, attachment) == Some(generation),
        }
    }

    pub(super) fn has_ready_frame(&self, target: Target, attachment: u64) -> bool {
        self.ready(target, attachment).is_some()
    }

    fn result(&self, selected: Option<u64>) -> Option<Result<(u64, u64), String>> {
        let open = self.opening.as_ref()?;
        if let Some(error) = &open.failure {
            return Some(Err(error.clone()));
        }
        let attachment = open.attachment.filter(|id| selected == Some(*id))?;
        if let Some(frame) = self.frames.get(&attachment)
            && frame.target == open.target
            && frame.current(&self.display_revisions)
            && let WindowPresentation::Failed(reason) = &frame.state
        {
            return Some(Err(format!(
                "{}未能显示画面：{reason}",
                open.target.label()
            )));
        }
        match open.target {
            Target::Window(_) => self.frames.get(&attachment).and_then(|frame| {
                (frame.target == open.target
                    && !matches!(frame.state, WindowPresentation::Failed(_)))
                .then_some(frame.last_ready_generation)
                .flatten()
                .map(|generation| Ok((attachment, generation)))
            }),
            Target::Display(_) => self
                .ready(open.target, attachment)
                .map(|generation| Ok((attachment, generation))),
        }
    }
}

impl RemoteSession {
    pub(crate) async fn focus_presented(
        &self,
        presented: &PresentedView,
        task_view: std::sync::Arc<crate::task_view::TaskView>,
        origin: isize,
        guard: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.focus_presented_inner(presented, Some(task_view), origin, guard)
            .await
    }

    /// Focuses a presented transient popup (`WS_EX_TOOLWINDOW | WS_EX_TOPMOST`)
    /// without invoking `IVirtualDesktopManager` / Task View desktop switching.
    pub(crate) async fn focus_presented_popup(
        &self,
        presented: &PresentedView,
        guard: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.focus_presented_inner(presented, None, 0, guard).await
    }

    async fn focus_presented_inner(
        &self,
        presented: &PresentedView,
        task_view: Option<std::sync::Arc<crate::task_view::TaskView>>,
        origin: isize,
        guard: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), String> {
        let (session, target) = self.presented_target(presented).ok_or("画面已变化。")?;
        if matches!(target, Target::Display(_)) && task_view.is_none() {
            return Err("任务视图不可用。".to_owned());
        }
        self.mapping_step(session, Some(presented.grant), |client, id| match target {
            Target::Window(window) => {
                let remote = self.observer.config.backend_id.clone();
                let task_view = task_view.clone();
                client.focus_presented(
                    id,
                    session.1,
                    window,
                    presented.attachment,
                    presented.generation,
                    move |hwnd| {
                        if hwnd == 0 {
                            return guard();
                        }
                        if !guard() {
                            return false;
                        }
                        if let Some(task_view) = &task_view {
                            task_view.leave_for_window(
                                &remote,
                                windows::Win32::Foundation::HWND(hwnd as _),
                                &guard,
                            );
                        }
                        guard()
                    },
                )
            }
            Target::Display(display) => {
                let task_view = task_view
                    .clone()
                    .expect("task_view checked before mapping_step");
                let remote = self.observer.config.backend_id.clone();
                let name = self.observer.config.name.clone();
                let preferred_monitor = (origin == 0)
                    .then(|| self.observer.desktop_monitor_hint())
                    .flatten();
                client.focus_presented_display(
                    id,
                    session,
                    display,
                    presented.attachment,
                    presented.generation,
                    anyremote_debug_client::DisplayFocus {
                        anchor: (origin != 0).then_some(origin),
                        preferred_monitor,
                        is_current: Box::new(guard),
                        enter: Box::new(move |hwnd, current| {
                            use crate::task_view::Enter;
                            let window = windows::Win32::Foundation::HWND(hwnd as _);
                            match task_view.enter(&remote, &name, window, current) {
                                Ok(Enter::Switched) => Ok(true),
                                Ok(Enter::Cancelled) => Ok(false),
                                Err(error) if error.can_fallback() => {
                                    diagnostic!("Using fullscreen on the current desktop: {error}");
                                    Ok(current())
                                }
                                Err(error) => Err(format!("无法切换到远端的专用桌面：{error}")),
                            }
                        }),
                    },
                )
            }
        })
        .await
    }

    fn presented_target(&self, presented: &PresentedView) -> Option<((u64, u64), Target)> {
        let state = self.observer.observed.lock().unwrap();
        let (session, connection) = state.connection.filter(|_| state.allowed)?;
        let frame = state.presentation.frames.get(&presented.attachment)?;
        (state.selected == Some(presented.attachment)
            && state.launch.grant == presented.grant
            && frame.target.token(self.attempt(), session, connection) == presented.target_id
            && state.presentation.focusable(
                frame.target,
                presented.attachment,
                presented.generation,
            ))
        .then_some(((session, connection), frame.target))
    }

    pub(super) async fn open_target(
        &self,
        operation: OwnedMutexGuard<()>,
        session: (u64, u64),
        target: Target,
        grant: Option<Grant>,
    ) -> Result<PresentedView, String> {
        let this = self.clone();
        // A WebView can disappear while Attach is on the wire. Keep ownership
        // of the serialized transaction through its response and any cleanup.
        tokio::spawn(async move {
            let _operation = operation;
            this.present_target(session, target, grant).await
        })
        .await
        .map_err(|_| "窗口映射操作已中断。".to_owned())?
    }

    async fn present_target(
        &self,
        session: (u64, u64),
        target: Target,
        grant: Option<Grant>,
    ) -> Result<PresentedView, String> {
        let (mut changed, grant) = {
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
                .find(|a| a.connection_id == session.1 && target.matches(a.target))
                .map(|a| a.id);
            let grant = state.launch.grant;
            if let Target::Display(display) = target
                && !state.presentation.display_revisions.contains_key(&display)
            {
                return Err("远端显示器已不可用。".into());
            }
            (
                state.presentation.begin(target, attachment, Some(grant)),
                grant,
            )
        };
        let select_started = std::time::Instant::now();
        let selected = match target {
            Target::Window(window) => self.select_window_target(session, window, grant).await,
            Target::Display(display) => self.select_display_target(session, display, grant).await,
        };
        let select_ms = select_started.elapsed().as_millis();
        let wait_started = std::time::Instant::now();
        let result = match selected {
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
                .unwrap_or_else(|_| Err(format!("等待{}首帧超时。", target.label())))
            }
        };
        let wait_frame_ms = wait_started.elapsed().as_millis();
        if select_ms + wait_frame_ms >= 350 {
            let msg = format!(
                "open_target_slow target={target:?} select_ms={select_ms} wait_frame_ms={wait_frame_ms} ok={}",
                result.is_ok()
            );
            diagnostic!("{msg}");
            anyremote_debug_client::log_diagnostic(&msg);
        }
        let (result, cleanup) = {
            let mut state = self.observer.observed.lock().unwrap();
            // A directory or frame can advance between waking and releasing the
            // operation. Never return a receipt for a viewport that just retired.
            let result = result.and_then(|_| {
                state
                    .presentation
                    .result(state.selected)
                    .unwrap_or_else(|| Err("画面已变化，请重试。".into()))
            });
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
                .mapping_step(session, Some(grant), |client, id| {
                    client.close_view(id, session.1, attachment)
                })
                .await
            {
                diagnostic!("Cannot release the failed window attachment {attachment}: {error}");
                if let Err(reason) = &result
                    && self.target_attachment(session.1, target) == Some(attachment)
                {
                    return Err(format!("{reason} 未能关闭本次映射。"));
                }
            }
        }
        result.map(|(attachment, generation)| PresentedView {
            target_id: target.token(self.attempt(), session.0, session.1),
            grant,
            attachment,
            generation,
        })
    }
}

#[cfg(test)]
mod tests;
