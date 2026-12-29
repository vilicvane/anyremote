//! Wait for a fresh observation only when a held MOVE submitted no native input.
//! The user's UP follows those moves. Content drops require the actual final pixel.
//! Text requests share the input stream and retain their own TSF admission.
//! Explicit input release cancels the queue immediately.
use super::*;
use std::{collections::VecDeque, fmt};

#[cfg(test)]
#[path = "deferred/tests.rs"]
mod tests;

const CAPACITY: usize = 64;
const BUDGET: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runtime) struct Scope {
    identity: GestureIdentity,
    input: anyremote_session::InputSnapshot,
}

impl Scope {
    #[cfg(test)]
    pub(super) fn test(identity: GestureIdentity, input: anyremote_session::InputSnapshot) -> Self {
        Self { identity, input }
    }

    #[cfg(test)]
    fn connection(&self) -> u64 {
        self.identity.connection()
    }

    #[cfg(test)]
    fn attachment(&self) -> u64 {
        self.identity.attachment()
    }

    #[cfg(test)]
    fn hit(&self) -> RequestId {
        self.identity.hit()
    }

    #[cfg(test)]
    fn mapping_floor(&self) -> u64 {
        self.identity.mapping_floor()
    }

    #[cfg(test)]
    fn window(&self) -> u64 {
        self.identity.root().value()
    }

    #[cfg(test)]
    fn identity_mut(&mut self) -> &mut GestureIdentity {
        &mut self.identity
    }

    fn belongs_to_press(&self, request: &InputRequest) -> bool {
        if request.validate().is_err()
            || request
                .observe_root_drag
                .is_some_and(|id| id != self.identity.hit())
        {
            return false;
        }
        let held = self.input.keyboard.epoch;
        match &request.command {
            InputCommand::Button {
                epoch,
                mapping_id,
                button: anyremote_session::Button::Left,
                down: false,
                ..
            } => *epoch == held && *mapping_id >= self.identity.mapping_floor(),
            InputCommand::Button { epoch, .. }
            | InputCommand::PointerMove { epoch, .. }
            | InputCommand::PointerFrame { epoch, .. }
            | InputCommand::Text { epoch, .. }
            | InputCommand::Wheel { epoch, .. } => *epoch == held,
            InputCommand::Keyboard { events, .. } => events.iter().all(|e| {
                matches!(e,
                anyremote_session::KeyboardEvent::KeyEvent { epoch, .. } if *epoch == held)
            }),
            InputCommand::BeginClick { .. }
            | InputCommand::BeginPointer { .. }
            | InputCommand::Hover { .. }
            | InputCommand::HoverWheel { .. } => false,
            InputCommand::Release => true,
        }
    }

    fn matches(&self, connection: u64, request: &InputRequest) -> bool {
        request.validate().is_ok()
            && connection == self.identity.connection()
            && request.attachment == self.identity.attachment()
            && request.observe_root_drag == Some(self.identity.hit())
            && matches!(request.command, InputCommand::PointerMove { epoch, mapping_id, .. }
                if epoch == self.input.keyboard.epoch
                    && mapping_id >= self.identity.mapping_floor())
    }

    /// Advance only the expected keys for an ordered modifier batch. The next
    /// queued input still compares the entire prediction to the live lease.
    fn record_modifiers(&mut self, command: &InputCommand) {
        let Some(events) = drag_modifiers(command, self.input.keyboard.epoch) else {
            return;
        };
        let keys = &mut self.input.keyboard.pressed;
        for event in events {
            if let anyremote_session::KeyboardEvent::KeyEvent { key, down, .. } = event {
                let physical = anyremote_input::KeyIdentity::from(*key);
                let index = keys
                    .iter()
                    .position(|old| physical.same_physical_key((*old).into()));
                match (down, index) {
                    (true, None) => keys.push(*key),
                    (false, Some(i)) => {
                        keys.remove(i);
                    }
                    _ => {}
                }
            }
        }
    }
}

struct QueuedInput {
    request: InputRequest,
    deadline: Instant,
}

impl QueuedInput {
    fn new(request: InputRequest, received: Instant) -> Self {
        Self {
            request,
            deadline: received + BUDGET,
        }
    }
}

pub(super) struct Pending {
    scope: Scope,
    requests: VecDeque<QueuedInput>,
    // Requests received after the physical UP belong to normal input. Hold
    // them in wire order until the UP finishes, then admit each one afresh.
    following: VecDeque<InputRequest>,
    after_observation: u64,
    root_loop_release: bool,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum PendingText {
    DispatchClose,
    Queued,
    Busy,
}

impl Pending {
    #[cfg(test)]
    pub(super) fn test_new(
        scope: Scope,
        request: InputRequest,
        generation: u64,
        now: Instant,
    ) -> Self {
        Self::new(scope, request, generation, now)
    }

    fn new(scope: Scope, request: InputRequest, generation: u64, now: Instant) -> Self {
        Self {
            scope,
            requests: VecDeque::from([QueuedInput::new(request, now)]),
            following: VecDeque::new(),
            after_observation: generation,
            root_loop_release: false,
        }
    }

    // A pending queue always contains its unsubmitted head. Following input
    // cannot postpone that request, and completed input cannot expire its successors.
    fn deadline(&self) -> Instant {
        self.requests
            .front()
            .expect("pending input has a head")
            .deadline
    }

    fn push(&mut self, request: InputRequest, received: Instant) -> bool {
        // A text request and its Close never consume a MOVE or terminal UP slot.
        if self.has_release()
            || self.requests.len() >= CAPACITY
                && self
                    .requests
                    .iter()
                    .filter(|r| {
                        matches!(
                            r.request.command,
                            InputCommand::PointerMove { .. } | InputCommand::Keyboard { .. }
                        )
                    })
                    .count()
                    >= CAPACITY
        {
            return false;
        }
        self.requests.push_back(QueuedInput::new(request, received));
        true
    }

    fn stage_text(
        &mut self,
        request: &InputRequest,
        command: &anyremote_session::TextCommand,
    ) -> PendingText {
        use anyremote_session::TextCommand::Close;
        // One text operation and an optional Close retain their original order.
        // A Close by itself may retire an in-flight composition immediately.
        let has_text = self
            .requests
            .iter()
            .any(|r| matches!(r.request.command, InputCommand::Text { .. }));
        let close = matches!(command, Close { .. });
        if close && !has_text {
            return PendingText::DispatchClose;
        }
        let now = Instant::now();
        if now >= self.deadline() {
            return PendingText::Busy;
        }
        let admitted = if close {
            // Cleanup can use an old keyboard epoch. Its generation is checked
            // by the text handler when it follows the earlier Open or Apply.
            request.validate().is_ok()
                && !self.requests.iter().any(|r| {
                    matches!(
                        r.request.command,
                        InputCommand::Text {
                            command: Close { .. },
                            ..
                        }
                    )
                })
        } else {
            !has_text && self.scope.belongs_to_press(request)
        };
        if !admitted {
            return PendingText::Busy;
        }
        self.requests
            .push_back(QueuedInput::new(request.clone(), now));
        PendingText::Queued
    }

    fn queue_move(
        &mut self,
        connection: u64,
        request: &InputRequest,
        unchanged: bool,
        now: Instant,
    ) -> std::result::Result<(), &'static str> {
        if now >= self.deadline() {
            return Err("held motion deadline expired");
        }
        if !unchanged {
            return Err("held motion scope changed");
        }
        let modifier = connection == self.scope.identity.connection()
            && request.attachment == self.scope.identity.attachment()
            && self.scope.belongs_to_press(request)
            && drag_modifiers(&request.command, self.scope.input.keyboard.epoch).is_some();
        if self.scope.matches(connection, request) || modifier {
            if self.has_release() {
                return Err("held motion arrived after left up");
            }
            return self
                .push(request.clone(), now)
                .then_some(())
                .ok_or("held motion queue full");
        }
        Err(match &request.command {
            InputCommand::Release => "explicit input release",
            InputCommand::PointerMove { .. } if request.observe_root_drag.is_none() => {
                "unbound move preceded pending motion"
            }
            InputCommand::PointerMove { .. } => "move does not match pending mapping",
            _ if is_left_up(request) => "left up could not follow pending root motion",
            _ => "other input preceded pending motion",
        })
    }

    fn has_release(&self) -> bool {
        self.requests
            .back()
            .is_some_and(|queued| is_left_up(&queued.request))
    }

    fn queue_release(&mut self, connection: u64, request: &InputRequest) -> bool {
        if self.has_release()
            || self.scope.identity.connection() != connection
            || self.scope.identity.attachment() != request.attachment
            || !self.scope.belongs_to_press(request)
            || !is_left_up(request)
        {
            return false;
        }
        // The terminal UP has its own single slot after the bounded MOVE queue.
        self.requests
            .push_back(QueuedInput::new(request.clone(), Instant::now()));
        true
    }

    fn ready(&self, sealed: Option<u64>) -> bool {
        sealed.is_some_and(|generation| generation != self.after_observation)
    }

    fn push_after_release(&mut self, request: &InputRequest) -> bool {
        if self.following.len() >= CAPACITY
            || request.validate().is_err()
            || request.observe_root_drag == Some(self.scope.identity.hit())
        {
            return false;
        }
        if is_left_up(request) {
            let last_left = self.following.iter().rev().find_map(|r| match r.command {
                InputCommand::Button {
                    button: anyremote_session::Button::Left,
                    down,
                    ..
                } => Some(down),
                InputCommand::BeginClick {
                    button: anyremote_session::Button::Left,
                    ..
                } => Some(true),
                _ => None,
            });
            if last_left != Some(true) {
                return false;
            }
        }
        self.following.push_back(request.clone());
        true
    }

    fn diagnostic(&self, state: &str) {
        crate::diagnostic!(
            "{}",
            serde_json::json!({
                "event": "held_motion_queue", "connection_id": self.scope.identity.connection(),
                "attachment": self.scope.identity.attachment(), "first_request_id": self.requests.front().map(|r| r.request.id),
                "count": self.requests.len(), "state": state,
                "has_physical_up": self.has_release(), "hit_request_id": self.scope.identity.hit(),
            })
        );
    }
}

fn is_left_up(request: &InputRequest) -> bool {
    matches!(
        request.command,
        InputCommand::Button {
            button: anyremote_session::Button::Left,
            down: false,
            ..
        }
    )
}

fn command_kind(command: &InputCommand) -> &'static str {
    match command {
        InputCommand::PointerMove { .. } => "move",
        InputCommand::Button {
            button: anyremote_session::Button::Left,
            down: false,
            ..
        } => "left_up",
        InputCommand::Button { down: false, .. } => "other_button_up",
        InputCommand::Button { down: true, .. } => "button_down",
        InputCommand::BeginClick { .. } => "begin_click",
        InputCommand::Release => "release",
        InputCommand::Keyboard { .. } => "keyboard",
        InputCommand::Text { command, .. } => match command {
            anyremote_session::TextCommand::Open { .. } => "text_open",
            anyremote_session::TextCommand::OpenDesktop { .. } => "text_open_desktop",
            anyremote_session::TextCommand::Snapshot { .. } => "text_snapshot",
            anyremote_session::TextCommand::Apply { .. } => "text_apply",
            anyremote_session::TextCommand::Close { .. } => "text_close",
        },
        InputCommand::Wheel { .. } => "wheel",
        InputCommand::BeginPointer { .. } => "begin_pointer",
        InputCommand::PointerFrame { .. } => "pointer_frame",
        InputCommand::Hover { .. } => "hover",
        InputCommand::HoverWheel { .. } => "hover_wheel",
    }
}

#[derive(Debug)]
struct ProvenNoWrite(&'static str);
impl fmt::Display for ProvenNoWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ProvenNoWrite {}

pub(super) fn awaiting_observation() -> anyhow::Error {
    ProvenNoWrite("held movement awaits controller observation").into()
}

pub(in crate::runtime) fn awaiting_drop_target() -> anyhow::Error {
    ProvenNoWrite("ordered release awaits native drop target or stable endpoint").into()
}

pub(super) fn is_deferred(error: &anyhow::Error) -> bool {
    error.is::<ProvenNoWrite>()
}

pub(super) fn prewrite_read<T>(
    read: impl FnOnce() -> std::result::Result<T, anyremote_windows_control::Error>,
) -> Result<T> {
    read().map_err(|error| prewrite_error(error.into()))
}

// Only for reads which finished before the native input controller was called.
pub(super) fn prewrite_error(error: anyhow::Error) -> anyhow::Error {
    if matches!(
        error.downcast_ref(),
        Some(anyremote_windows_control::Error::StateChanged)
    ) {
        ProvenNoWrite("held input awaits stable window geometry").into()
    } else {
        error
    }
}

impl Runtime {
    /// Invalidate every gesture-owned input state, release native ownership,
    /// and give each already queued request one terminal reply. Keeping the
    /// pending lane local preserves its private queue representation while the
    /// scene fence remains callable from the parent runtime.
    pub(in crate::runtime) fn invalidate_scene_input(
        &mut self,
        reason: &str,
    ) -> Option<CleanupResult> {
        let pending = self.hit_tests.drag.pending.take();
        let owned = self.hit_tests.drag.active.is_some() || pending.is_some();
        self.hit_tests.drag.invalidate();
        if !owned {
            return None;
        }
        let cleanup = self.release_view();
        if let Some(pending) = pending {
            pending.diagnostic(reason);
            self.reject_pending_input(pending, reason, Some(cleanup.clone()));
        }
        Some(cleanup)
    }

    pub(in crate::runtime) fn live_held_scope(&self) -> Option<Scope> {
        let press = self.hit_tests.drag.active.as_ref()?;
        self.root_gesture_scope(press.identity, &press.original, true)
            .map(|(scope, _)| scope)
    }

    fn root_gesture_scope(
        &self,
        identity: GestureIdentity,
        original: &WindowSnapshot,
        left_held: bool,
    ) -> Option<(Scope, &TrackedWindow)> {
        let now = Instant::now();
        if let Some(retained) = self.retained_drag.as_ref().filter(|r| {
            r.connection_id == identity.connection() && r.origin_attachment == identity.attachment()
        }) {
            if !left_held
                || !self.gesture_identity_current(&identity)
                || self.catalog_fault.is_some()
                || self.viewport.busy()
                || self.cleanup_recovery.is_some()
                || retained.target.id() != original.id
                || now >= retained.deadline
            {
                return None;
            }
            let input = retained.input_snapshot();
            if !input.keyboard.synchronized
                || input.keyboard.epoch != identity.epoch()
                || !retained.input.owns_button(anyremote_input::Button::Left)
            {
                return None;
            }
            let sibling_alive = match Self::retained_drag_sibling_state(retained, original) {
                Some(ThreadDragOwner::SiblingActive(_)) => true,
                Some(ThreadDragOwner::SiblingPending(_)) => {
                    retained.allows_pending_thread_drag(now)
                }
                _ => false,
            };
            if !sibling_alive {
                return None;
            }
            return Some((Scope { identity, input }, &retained.target));
        }
        let active = self.active.as_ref()?;
        let view = active.view.window().ok()?;
        let member = self.catalog.members.get(&identity.root().value())?;
        let input = active.input_snapshot()?;
        let live_snapshot = live_snapshot_retry(&view.target).ok();
        let probe = live_snapshot.as_ref().unwrap_or(&member.snapshot);
        let thread_owner = left_held
            .then(|| {
                thread_drag_owner_retry(&view.input, original, probe)
                    .ok()
                    .flatten()
            })
            .flatten();
        let was_thread_drag = self
            .hit_tests
            .drag
            .active
            .as_ref()
            .is_some_and(|p| p.delivery.is_thread_drag());
        let sibling_drag = left_held
            && match thread_owner {
                Some(ThreadDragOwner::SiblingActive(_)) => true,
                Some(ThreadDragOwner::SiblingPending(_)) => view.allows_pending_thread_drag(now),
                None => {
                    // SAFETY: read-only foreground query during a bounded pending transition.
                    let fg = unsafe { GetForegroundWindow() };
                    (fg.0.is_null()
                        && view
                            .pending_thread_drag
                            .is_some_and(|pending| now < pending.deadline))
                        || (was_thread_drag
                            && (fg.0.is_null()
                                || view.target.owns_cleanup_thread_window(fg).unwrap_or(false))
                            && view.allows_pending_thread_drag(now))
                }
                _ => false,
            };
        let source_drag = left_held
            && match thread_owner {
                Some(ThreadDragOwner::SourceMove { .. }) => true,
                Some(ThreadDragOwner::SourcePending) => view.allows_pending_thread_drag(now),
                _ => false,
            };
        let source_pending_gap = left_held
            && matches!(thread_owner, Some(ThreadDragOwner::SourcePending))
            && view.allows_pending_thread_drag(now);
        if !self.gesture_identity_current(&identity)
            || self.catalog_fault.is_some()
            || self.viewport.busy()
            || self.cleanup_recovery.is_some()
            || member.role != WindowRole::Independent
            || probe.owner != original.owner
            || (!probe.foreground && !sibling_drag && !source_pending_gap)
            || (!probe.visible && !sibling_drag)
            || !probe.enabled
            || probe.minimized
            || (probe.maximized != original.maximized
                && !(source_drag && original.maximized && !probe.maximized))
            || view.target.id() != original.id
            || member.target.id() != original.id
            || !input.keyboard.synchronized
            || input.keyboard.epoch != identity.epoch()
            || view.input.owns_button(anyremote_input::Button::Left) != left_held
        {
            return None;
        }
        let scope = Scope { identity, input };
        Some((scope, &view.target))
    }

    /// A failed catalog read can leave an existing gesture waiting for its next
    /// native observation. Input admission and final frame matching still run
    /// after the catalog has been published.
    pub(in crate::runtime) fn can_preserve_root_gesture_during_observation(
        &self,
        now: Instant,
    ) -> bool {
        let Some((identity, original, held)) = self.hit_tests.drag.observation_binding(now) else {
            return false;
        };
        let active_or_pending_thread_drag = held
            && (self.thread_drag_active()
                || self.thread_drag_pending()
                || self
                    .hit_tests
                    .drag
                    .active
                    .as_ref()
                    .is_some_and(|p| p.delivery.is_thread_drag()));
        self.root_gesture_scope(identity, original, held)
            .is_some_and(|(scope, target)| {
                if self.retained_drag.as_ref().is_some_and(|r| {
                    r.connection_id == scope.identity.connection()
                        && r.origin_attachment == scope.identity.attachment()
                }) {
                    return true;
                }
                let desktop = self.desktop_catalog_revision();
                let desktop_active = desktop.is_some() && desktop == self.observed_desktop_revision;
                self.catalog
                    .retains_root_grant(scope.identity.app(), original, desktop_active)
                    && (active_or_pending_thread_drag
                        || live_snapshot_retry(target).is_ok_and(|current| {
                            resize::same_content_frame(original, &current)
                                && (!original.maximized
                                    || original.layout_matches(&current)
                                        && original.position_revision == current.position_revision
                                        && original.window == current.window
                                        && original.client == current.client)
                        }))
            })
    }

    pub(in crate::runtime) fn held_motion_scope(
        &self,
        connection: u64,
        request: &InputRequest,
    ) -> Option<Scope> {
        if !matches!(request.command, InputCommand::PointerMove { .. })
            || request.observe_root_drag.is_none()
        {
            return None;
        }
        self.live_held_scope()
            .filter(|scope| scope.matches(connection, request))
    }

    pub(in crate::runtime) fn held_observation_error(
        &self,
        before: Option<&Scope>,
        error: anyhow::Error,
    ) -> anyhow::Error {
        // observe() may have released control, retired the root or removed a
        // family member. Such cleanup invalidates keyboard synchronization;
        // never bridge it merely because require_observed returns StateChanged.
        if error.is::<anyremote_windows_control::Error>()
            && matches!(
                error.downcast_ref(),
                Some(anyremote_windows_control::Error::StateChanged)
            )
            && before.is_some_and(|scope| self.live_held_scope().as_ref() == Some(scope))
        {
            ProvenNoWrite("held input awaits catalog publication").into()
        } else {
            error
        }
    }

    pub(in crate::runtime) fn held_prewrite_pending(
        &self,
        before: Option<&Scope>,
        result: &Result<Option<u64>>,
    ) -> bool {
        if before.is_none()
            || !result
                .as_ref()
                .is_err_and(|error| error.is::<ProvenNoWrite>())
        {
            return false;
        }
        prewrite_pending(before, self.live_held_scope().as_ref(), result)
    }

    pub(in crate::runtime) fn input(&mut self, connection: u64, request: &InputRequest) {
        if self.missing_layout_landing(connection, request) {
            let cleanup = self.request_input_release();
            self.record_drag_input(connection, request, false, None)
                .expect("bookkeeping without a delivered press cannot fail");
            self.reject_queued_input(
                connection,
                request,
                "missing landing on held layout press",
                Some(cleanup),
            );
            return;
        }
        if request.gesture.is_some() && !self.owns_layout_sample(connection, request) {
            self.reject_queued_input(
                connection,
                request,
                "mapped pointer gestures were not negotiated",
                None,
            );
            return;
        }
        if let Some(pending) = &mut self.hit_tests.drag.pending
            && pending.scope.identity.connection() == connection
            && pending.scope.identity.attachment() == request.attachment
        {
            if let InputCommand::Text { epoch, command } = &request.command
                && !pending.has_release()
            {
                let disposition = pending.stage_text(request, command);
                crate::diagnostic!(
                    "{}",
                    serde_json::json!({
                        "event": "held_motion_text", "connection_id": connection,
                        "attachment": request.attachment, "request_id": request.id,
                        "pending_hit": pending.scope.identity.hit(), "incoming": command_kind(&request.command),
                        "state": disposition,
                    })
                );
                match disposition {
                    PendingText::DispatchClose => {
                        self.text_input(connection, request, *epoch, command)
                    }
                    PendingText::Busy => self.reject_queued_input(
                        connection,
                        request,
                        "text cannot join pending pointer input",
                        None,
                    ),
                    PendingText::Queued => {}
                }
                return;
            }
            if pending.has_release() && !matches!(request.command, InputCommand::Release) {
                if !pending.push_after_release(request) {
                    self.reject_queued_input(
                        connection,
                        request,
                        "invalid or excess input after queued release",
                        None,
                    );
                }
                return;
            }
            if self.queue_ordered_release_if(connection, request, |rt, scope| {
                rt.live_held_scope().as_ref() == Some(scope)
            }) {
                if let Some(active) = &mut self.active
                    && let ViewResources::Window(view) = &mut active.view
                {
                    view.drag_visual_press = None;
                }
                // Record terminal intent, without authorizing a write. If the
                // root already owned a native loop it must retain that route.
                let root = self.root_move_capture().is_ok() || self.thread_drag_active();
                self.hit_tests
                    .drag
                    .pending
                    .as_mut()
                    .unwrap()
                    .root_loop_release = root;
                return;
            }
        }
        self.input_with(connection, request, Self::live_held_scope, Self::input_once);
    }

    fn queue_ordered_release_if(
        &mut self,
        connection: u64,
        request: &InputRequest,
        eligible: impl FnOnce(&Self, &Scope) -> bool,
    ) -> bool {
        is_left_up(request)
            && self.hit_tests.drag.pending.as_ref().is_some_and(|pending| {
                Instant::now() < pending.deadline() && eligible(self, &pending.scope)
            })
            && self
                .hit_tests
                .drag
                .pending
                .as_mut()
                .is_some_and(|pending| pending.queue_release(connection, request))
    }

    pub(super) fn root_move_capture(&self) -> std::result::Result<(), &'static str> {
        let press = self.hit_tests.drag.active.as_ref().ok_or("press ended")?;
        let view = self
            .active
            .as_ref()
            .and_then(|a| a.view.window().ok())
            .ok_or("window detached")?;
        // The window can still be moving while we decide whether to queue the
        // UP. Only the original root's live GUI routing matters at this point.
        if view.target.id() != press.original.id {
            return Err("pressed root replaced");
        }
        if !press.follow_root {
            return Err("press is bound to window content");
        }
        let gui = native_loop(&view.target, &press.original)?;
        if gui.hwndCapture != view.target.hwnd() {
            return Err("root does not hold pointer capture");
        }
        // SAFETY: Read-only foreground query on this controller's desktop.
        if unsafe { GetForegroundWindow() } != view.target.hwnd() {
            return Err("root lost foreground");
        }
        Ok(())
    }

    pub(in crate::runtime) fn has_active_or_pending_drag(&self) -> bool {
        self.hit_tests.drag.active.is_some() || self.hit_tests.drag.pending.is_some()
    }

    pub(in crate::runtime) fn thread_drag_active(&self) -> bool {
        let Some(press) = self.hit_tests.drag.active.as_ref() else {
            return false;
        };
        if matches!(press.motion, Motion::Resizing(_)) {
            return false;
        }
        if let Some(retained) = self.retained_drag.as_ref().filter(|r| {
            r.connection_id == press.identity.connection()
                && r.origin_attachment == press.identity.attachment()
        }) {
            if retained.target.id() != press.original.id {
                return false;
            }
            return matches!(
                thread_drag_owner_retry(&retained.input, &press.original, &press.original),
                Ok(Some(ThreadDragOwner::SiblingActive(_)))
            );
        }
        let Some(view) = self.active.as_ref().and_then(|a| a.view.window().ok()) else {
            return false;
        };
        if view.target.id() != press.original.id {
            return false;
        }
        let live = live_snapshot_retry(&view.target).ok();
        let probe = live.as_ref().unwrap_or(&view.previous);
        match thread_drag_owner_retry(&view.input, &press.original, probe) {
            Ok(Some(owner)) => press.handles_thread_drag(owner, probe),
            _ => false,
        }
    }

    pub(super) fn thread_drag_source_releasable(&self) -> bool {
        let Some(press) = self.hit_tests.drag.active.as_ref() else {
            return false;
        };
        let Some(view) = self.active.as_ref().and_then(|a| a.view.window().ok()) else {
            return false;
        };
        if view.target.id() != press.original.id {
            return false;
        }
        let live = live_snapshot_retry(&view.target).ok();
        let probe = live.as_ref().unwrap_or(&view.previous);
        matches!(
            thread_drag_owner_retry(&view.input, &press.original, probe),
            Ok(Some(ThreadDragOwner::SourcePending))
        )
    }

    pub(in crate::runtime) fn thread_drag_pending(&self) -> bool {
        let Some(press) = self.hit_tests.drag.active.as_ref() else {
            return false;
        };
        let now = Instant::now();
        if let Some(retained) = self.retained_drag.as_ref().filter(|r| {
            r.connection_id == press.identity.connection()
                && r.origin_attachment == press.identity.attachment()
        }) {
            if retained.target.id() != press.original.id || now >= retained.deadline {
                return false;
            }
            return matches!(
                Self::retained_drag_sibling_state(retained, &press.original),
                Some(ThreadDragOwner::SiblingPending(_))
            ) && retained.allows_pending_thread_drag(now);
        }
        let Some(view) = self.active.as_ref().and_then(|a| a.view.window().ok()) else {
            return false;
        };
        if view.target.id() != press.original.id {
            return false;
        }
        let live = live_snapshot_retry(&view.target).ok();
        let probe = live.as_ref().unwrap_or(&view.previous);
        match thread_drag_owner_retry(&view.input, &press.original, probe)
            .ok()
            .flatten()
        {
            Some(ThreadDragOwner::SiblingPending(_) | ThreadDragOwner::SourcePending) => {
                view.allows_pending_thread_drag(now)
            }
            None => {
                // SAFETY: read-only foreground query during a bounded pending transition.
                unsafe { GetForegroundWindow() }.0.is_null()
                    && view
                        .pending_thread_drag
                        .is_some_and(|pending| now < pending.deadline)
            }
            _ => false,
        }
    }

    pub(in crate::runtime) fn content_release_endpoint(
        &self,
        connection: u64,
        request: &InputRequest,
    ) -> Option<(
        anyremote_windows_control::WindowId,
        anyremote_windows_control::ScreenPoint,
    )> {
        let InputCommand::Button {
            epoch,
            down: false,
            button: anyremote_session::Button::Left,
            ..
        } = request.command
        else {
            return None;
        };
        let press = self.hit_tests.drag.active.as_ref()?;
        if press.identity.connection() != connection
            || press.identity.attachment() != request.attachment
            || press.identity.epoch() != epoch
            || request
                .observe_root_drag
                .is_some_and(|id| id != press.identity.hit())
            || press.motion != Motion::Undecided
            || self.root_move_capture().is_ok()
            || self.thread_drag_active()
            || self.thread_drag_source_releasable()
        {
            return None;
        }
        Some((press.original.id, press.delivery.source()?.point))
    }

    // The two callbacks separate retained ownership and the single attempt.
    // Tests can exercise this real actor queue without injecting native input.
    fn input_with(
        &mut self,
        connection: u64,
        request: &InputRequest,
        scope: impl Fn(&Self) -> Option<Scope>,
        mut attempt: impl FnMut(&mut Self, u64, &InputRequest) -> bool,
    ) {
        if let Some(pending) = &self.hit_tests.drag.pending
            && pending.scope.identity.connection() == connection
            && pending.scope.identity.attachment() == request.attachment
        {
            let unchanged = scope(self).as_ref() == Some(&pending.scope);
            let owns = unchanged || self.owns_original_press(&pending.scope);
            if owns && !pending.scope.belongs_to_press(request) {
                self.reject_queued_input(
                    connection,
                    request,
                    "another press has pending motion",
                    None,
                );
                return;
            }
            let pending = self.hit_tests.drag.pending.as_mut().unwrap();
            let now = Instant::now();
            let Err(reason) = pending.queue_move(connection, request, unchanged, now) else {
                return;
            };
            // A normal UP ignores its coordinates. After abandoning motion it
            // could commit a drop at the previous cursor position.
            let cancel = owns && !matches!(request.command, InputCommand::Release);
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "held_motion_interrupted", "connection_id": connection,
                    "attachment": request.attachment, "request_id": request.id,
                    "first_request_id": pending.requests.front().map(|r| r.request.id),
                    "pending_hit": pending.scope.identity.hit(), "incoming_hit": request.observe_root_drag,
                    "incoming": command_kind(&request.command), "state": reason,
                    "same_scope": unchanged, "owns_press": owns, "count": pending.requests.len(),
                    "time_left_us": pending.deadline().saturating_duration_since(now).as_micros() as u64,
                })
            );
            self.cancel_held_moves(Some(connection), Some(request.attachment), reason);
            if cancel {
                let cleanup = self.release_view();
                self.record_drag_input(connection, request, false, None)
                    .expect("bookkeeping without a delivered press cannot fail");
                self.reject_queued_input(
                    connection,
                    request,
                    "held gesture cancelled before pending motion reached its destination",
                    Some(cleanup),
                );
                return;
            }
        }
        if !attempt(self, connection, request) {
            // The target may close between the attempt's final validation and
            // this native identity read. A known no-write never justifies a
            // panic or retargeting the request onto another active press.
            let Some(scope) = scope(self) else {
                self.record_drag_input(connection, request, false, None)
                    .expect("bookkeeping without a delivered press cannot fail");
                self.reject_queued_input(
                    connection,
                    request,
                    "held motion scope ended before queueing",
                    None,
                );
                return;
            };
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "held_motion_deferred", "connection_id": connection,
                    "attachment": request.attachment, "request_id": request.id,
                })
            );
            self.hit_tests.drag.pending = Some(Pending::new(
                scope,
                request.clone(),
                self.observation_generation,
                Instant::now(),
            ));
        }
    }

    pub(in crate::runtime) fn owns_original_press(&self, scope: &Scope) -> bool {
        self.hit_tests.drag.active.as_ref().is_some_and(|press| {
            press.identity.hit() == scope.identity.hit()
                && press.identity.epoch() == scope.input.keyboard.epoch
                && press.identity.attachment() == scope.identity.attachment()
                && press.identity.connection() == scope.identity.connection()
        }) && (self.active.as_ref().is_some_and(|active| {
            active.identity.id == scope.identity.attachment()
                && active.identity.connection_id == scope.identity.connection()
                && active.view.keyboard_state().epoch == scope.input.keyboard.epoch
                && active.view.owns_button(anyremote_input::Button::Left)
        }) || self.retained_drag.as_ref().is_some_and(|retained| {
            retained.origin_attachment == scope.identity.attachment()
                && retained.connection_id == scope.identity.connection()
                && retained.input.keyboard_state().epoch == scope.input.keyboard.epoch
                && retained.input.owns_button(anyremote_input::Button::Left)
        }))
    }

    pub(in crate::runtime) fn held_move_deadline(&self) -> Option<Instant> {
        let pending = self.hit_tests.drag.pending.as_ref()?;
        let dispatch = self.dispatch_deadline(&pending.requests.front()?.request);
        let mut deadline = dispatch.map_or(pending.deadline(), |at| at.min(pending.deadline()));
        if self.catalog_fault.is_none() && self.thread_drag_active() {
            deadline = deadline.min(Instant::now());
        } else if self.thread_drag_pending() {
            // Bounded short wakeup only while a same-thread drag transition is
            // settling capture / GUI_INMOVESIZE (at most THREAD_DRAG_GRACE).
            deadline = deadline.min(Instant::now() + Duration::from_millis(8));
        }
        Some(deadline)
    }

    pub(in crate::runtime) fn advance_held_moves(&mut self) {
        let require_root = self
            .hit_tests
            .drag
            .pending
            .as_ref()
            .is_some_and(|p| p.root_loop_release);
        self.advance_held_moves_with(Self::live_held_scope, |rt, connection, request| {
            if !is_left_up(request) {
                return rt.input_once(connection, request);
            }
            if rt.root_move_capture().is_ok()
                || rt.thread_drag_active()
                || rt.thread_drag_source_releasable()
            {
                return rt.input_once_at(connection, request, None);
            }
            if rt.thread_drag_pending() {
                return false;
            }
            if !require_root
                && let Some(endpoint) = rt.content_release_endpoint(connection, request)
            {
                return rt.input_once_at(connection, request, Some(endpoint));
            }
            let cleanup = rt.release_view();
            rt.reject_queued_input(
                connection,
                request,
                "ordered release lost its original route or final move",
                Some(cleanup),
            );
            true
        });
    }

    fn advance_held_moves_with(
        &mut self,
        scope: impl Fn(&Self) -> Option<Scope>,
        mut attempt: impl FnMut(&mut Self, u64, &InputRequest) -> bool,
    ) {
        let Some(mut pending) = self.hit_tests.drag.pending.take() else {
            return;
        };
        let unchanged = scope(self).as_ref() == Some(&pending.scope);
        if !unchanged || Instant::now() >= pending.deadline() {
            pending.diagnostic(if unchanged {
                "expired"
            } else {
                "scope changed"
            });
            let cleanup = (unchanged || self.owns_original_press(&pending.scope))
                .then(|| self.release_view());
            self.reject_pending_input(
                pending,
                "held motion authorization or deadline ended",
                cleanup,
            );
            return;
        }
        let sealed = (self.observation_recovery.is_none()
            && self.observed == self.tracker.revision()
            && self.observed_desktop_revision == self.desktop_catalog_revision())
        .then_some(self.observation_generation);
        let dispatch_ready = self.take_dispatch_wake(
            &pending
                .requests
                .front()
                .expect("pending input has a head")
                .request,
            Instant::now(),
        );
        if !(pending.ready(sealed)
            || sealed.is_some() && dispatch_ready
            || self.catalog_fault.is_none() && self.thread_drag_active())
        {
            self.hit_tests.drag.pending = Some(pending);
            return;
        }
        pending.diagnostic("resuming after observation");
        // At most CAPACITY moves. Native messages/authority and other clients
        // retain their normal actor turn; arrivals cannot extend this deadline.
        while let Some(queued) = pending.requests.pop_front() {
            let unchanged = scope(self).as_ref() == Some(&pending.scope);
            if !unchanged || Instant::now() >= queued.deadline {
                pending.requests.push_front(queued);
                pending.diagnostic(if unchanged {
                    "expired"
                } else {
                    "scope changed"
                });
                let cleanup = (unchanged || self.owns_original_press(&pending.scope))
                    .then(|| self.release_view());
                self.reject_pending_input(
                    pending,
                    "held motion ownership or deadline changed",
                    cleanup,
                );
                return;
            }
            if !attempt(self, pending.scope.identity.connection(), &queued.request) {
                pending.requests.push_front(queued);
                pending.after_observation = self.observation_generation;
                self.hit_tests.drag.pending = Some(pending);
                return;
            }
            pending.scope.record_modifiers(&queued.request.command);
        }
        // Input following UP has no authority from the old gesture. Only hand
        // it back to normal dispatch if that button was released in this lease.
        if pending.following.is_empty() {
            return;
        }
        let connection = pending.scope.identity.connection();
        let released = self.active.as_ref().is_some_and(|a| {
            let keys = a.view.keyboard_state();
            a.identity.connection_id == connection
                && a.identity.id == pending.scope.identity.attachment()
                && keys.synchronized
                && keys.epoch == pending.scope.input.keyboard.epoch
                && !a.view.owns_button(anyremote_input::Button::Left)
        });
        for request in pending.following {
            if released {
                self.input(connection, &request);
            } else {
                self.reject_queued_input(
                    connection,
                    &request,
                    "preceding button release did not complete",
                    None,
                );
            }
        }
    }

    pub(in crate::runtime) fn cancel_held_moves(
        &mut self,
        connection: Option<u64>,
        attachment: Option<u64>,
        reason: &str,
    ) {
        if self.hit_tests.drag.pending.as_ref().is_some_and(|p| {
            connection.is_none_or(|id| id == p.scope.identity.connection())
                && attachment.is_none_or(|id| id == p.scope.identity.attachment())
        }) && let Some(pending) = self.hit_tests.drag.pending.take()
        {
            pending.diagnostic(reason);
            self.reject_pending_input(pending, reason, None);
        }
    }

    fn reject_pending_input(
        &mut self,
        pending: Pending,
        reason: &str,
        cleanup: Option<CleanupResult>,
    ) {
        for request in pending
            .requests
            .into_iter()
            .map(|q| q.request)
            .chain(pending.following)
        {
            self.reject_queued_input(
                pending.scope.identity.connection(),
                &request,
                reason,
                cleanup.clone(),
            );
        }
    }

    fn reject_queued_input(
        &mut self,
        connection: u64,
        request: &InputRequest,
        reason: &str,
        cleanup: Option<CleanupResult>,
    ) {
        if matches!(request.command, InputCommand::Text { .. }) {
            self.input_event(
                connection,
                ServerEvent::TextResult {
                    request_id: request.id,
                    attachment: request.attachment,
                    generation: self.text.generation(request.attachment),
                    outcome: Err(crate::text::failure(
                        anyremote_text::FailureKind::Busy,
                        reason,
                    )),
                    cleanup: None,
                },
            );
            return;
        }
        let state = self
            .active
            .as_ref()
            .filter(|a| {
                a.identity.connection_id == connection && a.identity.id == request.attachment
            })
            .and_then(ActiveAttachment::input_snapshot)
            .or_else(|| {
                self.retained_drag
                    .as_ref()
                    .filter(|r| {
                        r.connection_id == connection && r.origin_attachment == request.attachment
                    })
                    .map(crate::attachment::RetainedDrag::input_snapshot)
            });
        self.input_event(
            connection,
            ServerEvent::InputResult {
                request_id: request.id,
                attachment: request.attachment,
                sequence: None,
                outcome: InputOutcome::Rejected {
                    error: Self::failure(ErrorCode::InputRejected, reason),
                },
                state,
                cleanup,
            },
        );
    }
}

fn prewrite_pending(
    before: Option<&Scope>,
    after: Option<&Scope>,
    result: &Result<Option<u64>>,
) -> bool {
    result
        .as_ref()
        .is_err_and(|error| error.is::<ProvenNoWrite>())
        && before.is_some()
        && before == after
}
