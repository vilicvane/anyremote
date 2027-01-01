//! Live APP streams share a session but only one selected view can admit input.
use super::*;
use std::collections::BTreeMap;

mod attach_preparation;
pub(super) mod attach_wait;
mod selection;
use attach_preparation::PreparedAttach;
#[cfg(test)]
pub(super) use attach_preparation::{AttachRead, conflict_once_for_test};

#[cfg(test)]
mod desktop_catalog_tests;

#[derive(Default)]
pub(super) struct Views {
    pub(super) parked: BTreeMap<u64, Passive>,
    sequences: HashMap<u64, u64>,
    pending_selection: Option<selection::Pending>,
}

pub(super) struct Passive {
    pub(super) identity: anyremote_session::Attachment,
    pub(super) target: TrackedWindow,
    previous: WindowSnapshot,
    family_foreground: bool,
    pub(super) stream: WindowStream,
    epoch_floor: u64,
}

impl Passive {
    #[cfg(test)]
    pub(in crate::runtime) fn new_for_test(
        identity: anyremote_session::Attachment,
        target: TrackedWindow,
        stream: WindowStream,
    ) -> Result<Self> {
        Ok(Self {
            previous: target.snapshot()?,
            identity,
            target,
            family_foreground: false,
            stream,
            epoch_floor: 0,
        })
    }

    fn park(active: ActiveAttachment) -> Self {
        let ViewResources::Window(window) = active.view else {
            unreachable!("desktop views cannot coexist with parked APP views")
        };
        let WindowView {
            target,
            input,
            drag_visual_press: _,
            pending_thread_drag: _,
            input_epoch_floor,
            previous,
            family_foreground,
            stream,
        } = *window;
        // Caller observed Complete before this drop. The desktop-unique native
        // controller does not exist in a passive capture/view resource.
        let epoch_floor = input.keyboard_state().epoch.max(input_epoch_floor);
        drop(input);
        Self {
            identity: active.identity,
            target,
            previous,
            family_foreground,
            stream,
            epoch_floor,
        }
    }

    fn activate(self, mut input: InputController) -> ActiveAttachment {
        input.set_drag_visual_observation(true);
        ActiveAttachment {
            identity: self.identity,
            view: ViewResources::Window(Box::new(WindowView {
                target: self.target,
                input,
                drag_visual_press: None,
                pending_thread_drag: None,
                input_epoch_floor: self.epoch_floor,
                previous: self.previous,
                family_foreground: self.family_foreground,
                stream: self.stream,
            })),
        }
    }

    pub(super) fn retire(self, state: &mut SessionState) -> Result<CleanupResult> {
        let release = state.detach(self.identity.connection_id, self.identity.id)?;
        Ok(if release {
            CleanupResult::Pending {
                error: Runtime::failure(
                    ErrorCode::CleanupPending,
                    "passive view unexpectedly retained an input lease",
                ),
            }
        } else {
            CleanupResult::Complete
        })
    }
}

pub(super) enum MediaView<'a> {
    Selected(&'a mut ActiveAttachment),
    Passive(&'a mut Passive),
}
impl MediaView<'_> {
    pub(super) fn identity(&self) -> &anyremote_session::Attachment {
        match self {
            Self::Selected(view) => &view.identity,
            Self::Passive(view) => &view.identity,
        }
    }
    pub(super) fn is_window(&self) -> bool {
        match self {
            Self::Selected(view) => matches!(view.view, ViewResources::Window(_)),
            Self::Passive(_) => true,
        }
    }
    pub(super) fn sent(&mut self, delivered: bool) {
        match self {
            Self::Selected(view) => view.view.sent(delivered),
            Self::Passive(view) => view.stream.sent(delivered),
        }
    }
    pub(super) fn request_keyframe(&mut self) {
        match self {
            Self::Selected(view) => view.view.request_keyframe(),
            Self::Passive(view) => view.stream.request_keyframe(),
        }
    }
    pub(super) fn complete(
        &mut self,
        revision: u64,
        frame: VideoFrame,
    ) -> Result<Option<(ServerEvent, VideoFrame)>> {
        match self {
            Self::Selected(view) => view.view.complete(revision, frame),
            Self::Passive(view) => view.stream.complete(revision, frame),
        }
    }
    pub(super) fn invalidated(&mut self, revision: u64) -> Result<bool> {
        match self {
            Self::Selected(view) => view.view.invalidated(revision),
            Self::Passive(view) => view.stream.invalidated(revision).map(|()| false),
        }
    }
}

#[derive(Debug)]
pub(super) struct CleanupPending(Failure);
impl CleanupPending {
    pub(super) fn check(result: CleanupResult) -> Result<()> {
        match result {
            CleanupResult::Complete => Ok(()),
            CleanupResult::Pending { error } => Err(Self(error).into()),
        }
    }
}
impl std::fmt::Display for CleanupPending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "previous view cleanup is pending: {}",
            self.0.message
        )
    }
}
impl std::error::Error for CleanupPending {}

impl Runtime {
    pub(super) fn view_count(&self) -> usize {
        self.parallel.parked.len() + usize::from(self.active.is_some())
    }

    pub(super) fn view(&self, attachment: u64) -> Option<&anyremote_session::Attachment> {
        self.active
            .as_ref()
            .filter(|view| view.identity.id == attachment)
            .map(|view| &view.identity)
            .or_else(|| {
                self.parallel
                    .parked
                    .get(&attachment)
                    .map(|view| &view.identity)
            })
    }

    pub(super) fn view_mut(&mut self, attachment: u64) -> Option<MediaView<'_>> {
        if self
            .active
            .as_ref()
            .is_some_and(|view| view.identity.id == attachment)
        {
            self.active.as_mut().map(MediaView::Selected)
        } else {
            self.parallel
                .parked
                .get_mut(&attachment)
                .map(MediaView::Passive)
        }
    }

    pub(super) fn require_selected(&self, connection: u64, attachment: u64) -> Result<()> {
        self.state.attachment(connection, attachment)?;
        ensure!(
            self.active
                .as_ref()
                .is_some_and(|view| view.identity.id == attachment
                    && view.identity.connection_id == connection),
            "attachment is not the selected view"
        );
        Ok(())
    }

    /// Direct fixture setup retains the original synchronous result. Network
    /// requests use attach_wait and share the same preparation/commit methods.
    #[cfg(test)]
    pub(super) fn attach_window(
        &mut self,
        connection: u64,
        request: RequestId,
        window_id: u64,
    ) -> Result<()> {
        self.check_window_attach(window_id)?;
        let target = self.capture_attach(window_id)?;
        match self.prepare_window_attach(&target)? {
            AttachRead::Ready(prepared) => {
                self.commit_window_attach(connection, request, *prepared)
            }
            AttachRead::ObservationChanged => {
                Err(anyremote_windows_control::Error::StateChanged.into())
            }
        }
    }

    fn window_attach_available(&self, window_id: u64) -> Result<()> {
        ensure!(
            self.view_count() < media_routes::MAX_VIEWS,
            "at most four simultaneous APP views are supported"
        );
        ensure!(
            !self
                .state
                .snapshot()
                .attachments
                .iter()
                .any(|view| view.target.window_id() == Some(window_id)),
            "this window already has a live view"
        );
        ensure!(
            self.active
                .as_ref()
                .is_none_or(|view| matches!(view.view, ViewResources::Window(_))),
            "detach the desktop before adding an APP view"
        );
        ensure!(
            self.broker_work.is_none()
                && self
                    .input_broker
                    .as_ref()
                    .is_none_or(|broker| broker.borrow().switch_ready()),
            "previous helper binding has not retired"
        );
        Ok(())
    }

    /// Existing cleanup is separate from retryable attachment reads. Any error
    /// here is terminal for the request, even if it contains StateChanged.
    #[cfg(test)]
    pub(in crate::runtime) fn check_window_attach(&mut self, window_id: u64) -> Result<()> {
        self.window_attach_available(window_id)?;
        CleanupPending::check(self.advance_parked_placements(true))?;
        if matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
            CleanupPending::check(self.poll_cleanup(true))?;
        }
        Ok(())
    }

    /// Checks whether a window open can proceed or must wait for an in-flight
    /// asynchronous TSF text-session close (`Ok(true)`). Native input quarantine
    /// (`CleanupPending`) and any other error still fail closed immediately.
    pub(in crate::runtime) fn check_window_attach_deferring_text_cleanup(
        &mut self,
        window_id: u64,
        poll_requested: bool,
    ) -> Result<bool> {
        self.window_attach_available(window_id)?;
        CleanupPending::check(self.advance_parked_placements(true))?;
        if let LeaseState::Releasing { attachment } = self.state.snapshot().lease {
            let text = self.text.cleanup(attachment);
            if let CleanupResult::Pending { error } = &text
                && error.code != ErrorCode::TextCleanupInProgress
            {
                CleanupPending::check(text)?;
            }
            match self.poll_cleanup(poll_requested) {
                CleanupResult::Complete => {}
                CleanupResult::Pending { error }
                    if error.code == ErrorCode::TextCleanupInProgress
                        && self.text.closing_generation(attachment).is_some() =>
                {
                    return Ok(true);
                }
                pending => CleanupPending::check(pending)?,
            }
        }
        Ok(false)
    }

    /// Consumes freshly prepared reads once. No error from this method is a
    /// retryable read result: controller creation can claim native state.
    pub(in crate::runtime) fn commit_window_attach(
        &mut self,
        connection: u64,
        request: RequestId,
        prepared: PreparedAttach,
    ) -> Result<()> {
        let PreparedAttach {
            target,
            snapshot,
            window,
            members,
        } = prepared;
        let window_id = target.id().value();
        self.window_attach_available(window_id)?;
        ensure!(!self.viewport.busy(), "viewport change is pending");
        ensure!(
            !matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }),
            "previous view cleanup is pending"
        );
        // Commit boundary. Controller/targets, worker and session attachment
        // ownership below must never be replayed after an observation error.
        let input = if self.view_count() == 0
            && self.retained_drag.is_none()
            && self.state.snapshot().lease == LeaseState::Available
        {
            let mut input = InputController::new(target.clone())?;
            let targets = super::interactive_input_targets(target.id(), &members);
            input.set_targets(&targets)?;
            Some(input)
        } else {
            None
        };
        let worker = self.media_routes.acquire()?;
        let identity = self.state.attach(
            connection,
            ViewTarget::Window {
                app_id: window.app_id,
                window_id,
            },
        )?;
        let selected = self.state.snapshot().selected_attachment == Some(identity.id);
        let initial_tier = if selected {
            crate::media_ipc::VideoTier::Active
        } else {
            crate::media_ipc::VideoTier::Background
        };
        let stream = match WindowStream::new_with_options(
            identity.clone(),
            &target,
            &members,
            worker.clone(),
            self.diagnostics,
            !selected,
            initial_tier,
        ) {
            Ok(stream) => stream,
            Err(error) => {
                self.state.detach(connection, identity.id)?;
                return Err(error);
            }
        };
        if let Err(error) = self.media_routes.bind(identity.id, &worker) {
            self.state.detach(connection, identity.id)?;
            return Err(error);
        }
        #[cfg(not(test))]
        self.media_routes.warm_standby();
        let view = Passive {
            identity: identity.clone(),
            target,
            previous: snapshot,
            family_foreground: members.iter().any(|member| {
                member.snapshot.visible && !member.snapshot.minimized && member.snapshot.foreground
            }),
            stream,
            epoch_floor: 0,
        };
        if selected {
            self.worker = worker;
            self.worker_error = None;
            self.active =
                Some(view.activate(input.expect("first view prepared the only input controller")));
            self.advance_input_scene("window attachment committed");
        } else {
            self.parallel.parked.insert(identity.id, view);
            // A passive parallel view owns no input controller. Keep an active
            // drag on the selected view alive (for example, attaching a newly
            // torn-off sibling window while the user is still dragging it).
            if !self.has_active_or_pending_drag() {
                self.advance_input_scene("window attachment committed");
            }
        }
        self.control_event(
            connection,
            ServerEvent::Attached {
                request_id: request,
                attachment: identity,
                view: ViewInfo::Window(window),
                selected,
            },
        );
        Ok(())
    }

    pub(super) fn select_view(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
    ) -> Result<()> {
        self.state.attachment(connection, attachment)?;
        ensure!(
            self.active
                .as_ref()
                .is_none_or(|view| view.identity.connection_id == connection),
            "another connection owns the selected view"
        );
        if self
            .active
            .as_ref()
            .is_some_and(|view| view.identity.id == attachment)
        {
            self.supersede_view_selection();
            self.advance_input_scene("selected view confirmed");
            self.control_event(
                connection,
                ServerEvent::ViewSelected {
                    request_id: request,
                    attachment,
                },
            );
            return Ok(());
        }
        ensure!(
            self.parallel.parked.contains_key(&attachment),
            "view is retired"
        );
        if self.active.is_none()
            && matches!(self.state.snapshot().lease, LeaseState::Releasing { .. })
        {
            CleanupPending::check(self.poll_cleanup(true))?;
        }
        ensure!(
            !self.viewport.busy(),
            "viewport cleanup or configuration is pending"
        );
        ensure!(self.activation.is_none(), "native activation is pending");
        self.supersede_view_selection();
        let cleanup = self.request_input_release();
        if self.defer_view_selection(connection, request, attachment, &cleanup) {
            return Ok(());
        }
        CleanupPending::check(cleanup)?;
        self.finish_view_selection(connection, request, attachment)
    }

    fn finish_view_selection(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
    ) -> Result<()> {
        let worker = self
            .media_routes
            .worker(attachment)
            .context("view media worker failed")?;
        if let Some(previous) = &self.active {
            self.cancel_microphone_attachment(
                previous.identity.connection_id,
                previous.identity.id,
            );
            self.clipboard_exchange
                .retire(previous.identity.connection_id, previous.identity.id);
        }
        if let Some(previous) = &self.active {
            self.viewport.park_placement(&previous.identity)?;
        }
        self.state.clear_selection(connection)?;
        if let Some(previous) = self.active.take() {
            let previous_id = previous.identity.id;
            let mut parked = Passive::park(previous);
            let tier = self.parked_video_tier(previous_id);
            let _ = parked.stream.set_video_tier(tier);
            self.parallel.parked.insert(previous_id, parked);
        }
        let prepared = (|| -> Result<_> {
            let target = self
                .parallel
                .parked
                .get(&attachment)
                .expect("view checked")
                .target
                .clone();
            let root_id = target.id();
            let members = self.catalog.family(root_id.value())?;
            let mut input = InputController::new(target)?;
            let targets = super::interactive_input_targets(root_id, &members);
            input.set_targets(&targets)?;
            Ok(input)
        })();
        let input = match prepared {
            Ok(input) => input,
            Err(error) => {
                self.control_event(
                    connection,
                    ServerEvent::ViewSelectionChanged {
                        selected_attachment: None,
                    },
                );
                return Err(error);
            }
        };
        self.state.select(connection, attachment)?;
        self.viewport.select_placement(attachment);
        let mut next = self
            .parallel
            .parked
            .remove(&attachment)
            .expect("view checked")
            .activate(input);
        if self.drag_boosted_attachment == Some(attachment) {
            self.drag_boosted_attachment = None;
        }
        self.occluded_attachments.remove(&attachment);
        if let ViewResources::Window(window) = &mut next.view {
            let _ = window
                .stream
                .set_active_mode(false, crate::media_ipc::VideoTier::Active);
        }
        // A fresh mapping frame plus the caller's new KeyboardReset/BeginClick
        // is still required; selection never synthesizes an epoch or native
        // activation. Use a lightweight delta refresh when the client already
        // has a live decode chain instead of forcing a full IDR on every switch.
        next.view.refresh_frame();
        self.active = Some(next);
        self.worker = worker;
        self.worker_error = None;
        self.advance_input_scene("selected view changed");
        self.publish_input_cleanup(CleanupResult::Complete);
        self.control_event(
            connection,
            ServerEvent::ViewSelected {
                request_id: request,
                attachment,
            },
        );
        Ok(())
    }

    pub(super) fn parked_video_tier(&self, attachment: u64) -> crate::media_ipc::VideoTier {
        if self.drag_boosted_attachment == Some(attachment) {
            crate::media_ipc::VideoTier::Active
        } else if self.occluded_attachments.contains(&attachment) {
            crate::media_ipc::VideoTier::Occluded
        } else {
            crate::media_ipc::VideoTier::Background
        }
    }

    pub(super) fn apply_window_occlusion(&mut self, connection: u64, attachments: &[u64]) {
        let mut owned: HashSet<u64> = self
            .parallel
            .parked
            .iter()
            .filter(|(_, view)| view.identity.connection_id == connection)
            .map(|(&id, _)| id)
            .collect();
        if let Some(active) = &self.active
            && active.identity.connection_id == connection
        {
            owned.insert(active.identity.id);
        }
        let next: HashSet<u64> = attachments
            .iter()
            .copied()
            .filter(|id| owned.contains(id))
            .collect();
        for id in &owned {
            if next.contains(id) {
                self.occluded_attachments.insert(*id);
            } else {
                self.occluded_attachments.remove(id);
            }
        }
        let drag_boosted = self.drag_boosted_attachment;
        if let Some(active) = &mut self.active
            && active.identity.connection_id == connection
        {
            match &mut active.view {
                ViewResources::Window(window) => {
                    // Never let a transient client occlusion report (for example while
                    // a newly attached window defers ShowWindow until frame #1) downgrade
                    // the actively selected view to 382 kbps Occluded.
                    let _ = window
                        .stream
                        .set_video_tier(crate::media_ipc::VideoTier::Active);
                }
                ViewResources::Desktop(desktop) => {
                    let paused = next.contains(&active.identity.id);
                    if let Err(error) = desktop.stream.set_paused(paused) {
                        crate::diagnostic!(
                            "desktop pause update failed: att={} paused={paused} {error:#}",
                            active.identity.id
                        );
                    }
                }
            }
        }
        for (&id, view) in &mut self.parallel.parked {
            if view.identity.connection_id != connection {
                continue;
            }
            let tier = if drag_boosted == Some(id) {
                crate::media_ipc::VideoTier::Active
            } else if next.contains(&id) {
                crate::media_ipc::VideoTier::Occluded
            } else {
                crate::media_ipc::VideoTier::Background
            };
            let _ = view.stream.set_video_tier(tier);
        }
    }

    pub(super) fn clear_connection_occlusion(&mut self, connection: u64) {
        let owned: HashSet<u64> = self
            .parallel
            .parked
            .iter()
            .filter(|(_, view)| view.identity.connection_id == connection)
            .map(|(&id, _)| id)
            .chain(
                self.active
                    .iter()
                    .filter(|view| view.identity.connection_id == connection)
                    .map(|view| view.identity.id),
            )
            .collect();
        for id in owned {
            self.occluded_attachments.remove(&id);
        }
    }

    pub(super) fn refresh_parallel_families(&mut self) -> Result<()> {
        let mut closed = Vec::new();
        let mut failed = Vec::new();
        for (id, view) in &mut self.parallel.parked {
            let window_id = view.target.id().value();
            let Some(root) = self.catalog.members.get(&window_id).filter(|member| {
                member.role == WindowRole::Independent
                    && member.app_id == view.identity.target.app_id().unwrap_or(0)
            }) else {
                closed.push(*id);
                continue;
            };
            let members = self.catalog.family(window_id)?;
            if let Err(error) = view.stream.observe(&members) {
                failed.push((*id, error));
                continue;
            }
            view.previous = root.snapshot.clone();
            view.family_foreground = members.iter().any(|member| member.snapshot.foreground);
        }
        for attachment in closed {
            self.retire_view_unsolicited(attachment, RetirementReason::SourceClosed);
        }
        for (attachment, error) in failed {
            crate::diagnostic!("parallel window stream observe failed: att={attachment} {error:#}");
            self.retire_view_unsolicited(
                attachment,
                RetirementReason::Failure(Self::failure(ErrorCode::Codec, error)),
            );
        }
        Ok(())
    }

    pub(super) fn retire_view_unsolicited(&mut self, attachment: u64, reason: RetirementReason) {
        let Some(view) = self.view(attachment) else {
            return;
        };
        let connection = view.connection_id;
        match self.retire(connection, attachment) {
            Ok(cleanup) => self.control_event(
                connection,
                ServerEvent::AttachmentRetired {
                    attachment,
                    reason,
                    cleanup,
                    retained_press: None,
                },
            ),
            Err(error) => self.control_event(
                connection,
                ServerEvent::Fault {
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::Platform, error),
                },
            ),
        }
    }

    pub(super) fn retire_parallel(&mut self, connection: Option<u64>, reason: RetirementReason) {
        let ids: Vec<_> = self
            .parallel
            .parked
            .values()
            .filter(|view| connection.is_none_or(|id| id == view.identity.connection_id))
            .map(|view| view.identity.id)
            .collect();
        for id in ids {
            self.retire_view_unsolicited(id, reason.clone());
        }
    }

    pub(super) fn remember_window_input(&mut self, request: &InputRequest) -> Result<()> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let ViewResources::Window(window) = &active.view else {
            return Ok(());
        };
        let (sequence, reset_epoch) = match &request.command {
            InputCommand::Keyboard { sequence, events } => (
                *sequence,
                match events.as_slice() {
                    [anyremote_session::KeyboardEvent::KeyboardReset { epoch, .. }] => Some(*epoch),
                    _ => None,
                },
            ),
            InputCommand::BeginClick {
                sequence, epoch, ..
            } => (*sequence, Some(*epoch)),
            _ => return Ok(()),
        };
        let previous = self
            .parallel
            .sequences
            .get(&request.attachment)
            .copied()
            .unwrap_or(0);
        if let Some(epoch) = reset_epoch {
            ensure!(
                sequence > previous && epoch > window.input_epoch_floor,
                "reset predates this view's retained input epoch or sequence"
            );
        }
        self.parallel
            .sequences
            .insert(request.attachment, previous.max(sequence));
        Ok(())
    }

    pub(super) fn forget_view_input(&mut self, attachment: u64) {
        self.parallel.sequences.remove(&attachment);
    }

    /// Publish live position updates during an active same-thread window drag,
    /// even when continuous motion keeps full desktop catalog discovery retrying.
    /// For `SourceMove`, broadcasts the moving primary window with its live
    /// `RootTranslation` tag; for `SiblingActive`, broadcasts moving parked
    /// sibling views.
    pub(in crate::runtime) fn publish_live_drag_positions(
        &mut self,
        owner: anyremote_windows_control::ThreadDragOwner,
    ) {
        if owner.is_source_move() {
            let update = self
                .active
                .as_ref()
                .and_then(|active| active.view.window().ok())
                .and_then(|view| {
                    let snapshot =
                        crate::runtime::hit_test::live_snapshot_retry(&view.target).ok()?;
                    if snapshot.client == view.previous.client
                        && snapshot.window == view.previous.window
                        && snapshot.maximized == view.previous.maximized
                    {
                        return None;
                    }
                    let window = self.info(&view.target, &snapshot).ok()?;
                    Some((snapshot, window))
                });
            if let Some((snapshot, window)) = update {
                if let Some(active) = self.active.as_mut()
                    && let Ok(view) = active.view.window_mut()
                {
                    view.previous = snapshot.clone();
                }
                self.announced.insert(window.window_id, window.clone());
                for connection in self.clients.keys().copied().collect::<Vec<_>>() {
                    let root_translation =
                        self.directory_translation_with(connection, &window, Some(&snapshot));
                    self.control_event(
                        connection,
                        ServerEvent::WindowChanged {
                            window: window.clone(),
                            root_translation,
                        },
                    );
                }
            }
            return;
        }
        if self.parallel.parked.is_empty() {
            return;
        }
        let mut updates = Vec::new();
        let mut closed = Vec::new();
        for (&id, view) in &self.parallel.parked {
            match view.target.snapshot() {
                Ok(snapshot) => {
                    if (snapshot.client != view.previous.client
                        || snapshot.window != view.previous.window
                        || snapshot.visible != view.previous.visible
                        || snapshot.foreground != view.previous.foreground)
                        && let Ok(window) = self.info(&view.target, &snapshot)
                    {
                        updates.push((id, snapshot, window));
                    }
                }
                Err(
                    anyremote_windows_control::Error::Closed
                    | anyremote_windows_control::Error::StaleTarget,
                ) => {
                    closed.push(id);
                }
                Err(_) => {}
            }
        }
        for (id, snapshot, window) in updates {
            if let Some(view) = self.parallel.parked.get_mut(&id) {
                view.previous = snapshot;
            }
            self.announced.insert(window.window_id, window.clone());
            self.broadcast(ServerEvent::WindowChanged {
                window,
                root_translation: None,
            });
        }
        for attachment in closed {
            self.retire_view_unsolicited(attachment, RetirementReason::SourceClosed);
        }
    }
}
