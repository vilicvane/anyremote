//! A view's native resources and the single path for releasing their input.
use crate::{
    desktop_stream::DesktopStream, input_broker::BrokerInput, window_stream::WindowStream,
};
use anyhow::{Context, Result, bail};
use anyremote_session::{
    Attachment, Button, CleanupResult, ErrorCode, Failure, InputSnapshot, LeaseState, ServerEvent,
    SessionState, media::VideoFrame,
};
use anyremote_windows_control::{
    DesktopInputController, InputController, ScreenPoint, TrackedDisplay, TrackedWindow,
    WindowSnapshot,
};

/// Bounded grace period for a same-thread window-drag transition (for example,
/// a newly torn-off sibling window settling into `GUI_INMOVESIZE`/capture, or
/// a brief `ReleaseCapture` -> `WM_SYSCOMMAND(SC_MOVE)` gap on the primary root).
pub(crate) const THREAD_DRAG_GRACE: std::time::Duration = std::time::Duration::from_millis(800);

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingThreadDrag {
    pub deadline: std::time::Instant,
}

/// Session-scoped drag input lease that outlives a closing origin `WindowView`
/// when a live same-thread sibling window carries the active LMB gesture (for
/// example, merging a single-tab browser window back into a sibling tab strip
/// before the user physically releases LMB).
///
/// The origin `WindowStream`, `PlacementLease`, media route, and `Catalog`
/// entry retire immediately; only the native `InputController` and
/// `TrackedWindow` (whose retained OS process handle prevents PID reuse)
/// survive until physical UP, explicit Release, disconnect, or loss of sibling
/// ownership.
pub(crate) struct RetainedDrag {
    pub connection_id: u64,
    pub origin_attachment: u64,
    pub press_id: anyremote_session::RequestId,
    pub target: TrackedWindow,
    pub input: InputController,
    pub pending_thread_drag: Option<PendingThreadDrag>,
    pub deadline: std::time::Instant,
}

impl RetainedDrag {
    pub(crate) fn input_snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            keyboard: self.input.keyboard_state().into(),
            buttons: [
                Button::Left,
                Button::Right,
                Button::Middle,
                Button::X1,
                Button::X2,
            ]
            .into_iter()
            .filter(|button| self.input.owns_button((*button).into()))
            .collect(),
        }
    }

    pub(crate) fn retain_pending_thread_drag(&mut self, now: std::time::Instant) -> bool {
        retain_pending_thread_drag_slot(&mut self.pending_thread_drag, now)
    }

    pub(crate) fn allows_pending_thread_drag(&self, now: std::time::Instant) -> bool {
        allows_pending_thread_drag_slot(self.pending_thread_drag, now)
    }

    pub(crate) fn release_native(&mut self) -> Result<()> {
        self.input.release_all().map_err(Into::into)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DragPress {
    pub down: anyremote_session::RequestId,
    pub detached: bool,
}
pub(crate) struct WindowView {
    pub target: TrackedWindow,
    pub input: InputController,
    /// Accepted DOWN that owns native artwork for this selection.
    pub drag_visual_press: Option<DragPress>,
    /// Bounded transition window for a same-thread drag handoff or capture gap.
    pub pending_thread_drag: Option<PendingThreadDrag>,
    /// Ended epoch retained when a passive view receives a fresh native owner.
    pub input_epoch_floor: u64,
    pub previous: WindowSnapshot,
    pub family_foreground: bool,
    pub stream: WindowStream,
}

impl WindowView {
    pub(crate) fn retain_pending_thread_drag(&mut self, now: std::time::Instant) -> bool {
        retain_pending_thread_drag_slot(&mut self.pending_thread_drag, now)
    }

    pub(crate) fn allows_pending_thread_drag(&self, now: std::time::Instant) -> bool {
        allows_pending_thread_drag_slot(self.pending_thread_drag, now)
    }
}

pub(crate) fn retain_pending_thread_drag_slot(
    slot: &mut Option<PendingThreadDrag>,
    now: std::time::Instant,
) -> bool {
    match *slot {
        Some(existing) => {
            if now < existing.deadline {
                // Preserve the original deadline even if the UI thread replaces
                // an intermediate HWND before settling capture or GUI_INMOVESIZE.
                true
            } else {
                *slot = None;
                false
            }
        }
        None => {
            *slot = Some(PendingThreadDrag {
                deadline: now + THREAD_DRAG_GRACE,
            });
            true
        }
    }
}

fn allows_pending_thread_drag_slot(
    slot: Option<PendingThreadDrag>,
    now: std::time::Instant,
) -> bool {
    match slot {
        Some(existing) => now < existing.deadline,
        None => true,
    }
}

pub(crate) struct DesktopView {
    pub target: TrackedDisplay,
    pub input: DesktopInputOwner,
    pub stream: DesktopStream,
}

/// Native input ownership stays entirely in one process for a desktop binding.
pub(crate) enum DesktopInputOwner {
    Local(Box<DesktopInputController>),
    Broker(BrokerInput),
}

impl DesktopInputOwner {
    fn local_mut(&mut self) -> Result<&mut DesktopInputController> {
        match self {
            Self::Local(input) => Ok(input),
            Self::Broker(_) => bail!("broker input requires asynchronous dispatch"),
        }
    }

    fn keyboard_state(&self) -> anyremote_input::KeyboardState {
        match self {
            Self::Local(input) => input.keyboard_state(),
            Self::Broker(input) => input.last_snapshot().keyboard.into(),
        }
    }

    fn owns_button(&self, button: anyremote_input::Button) -> bool {
        match self {
            Self::Local(input) => input.owns_button(button),
            Self::Broker(input) => input.last_snapshot().buttons.contains(&button.into()),
        }
    }

    fn release_all(&mut self) -> Result<()> {
        match self {
            Self::Local(input) => input.release_all().map_err(Into::into),
            Self::Broker(input) => input.release_all(),
        }
    }
}

/// Window and desktop input can only pair with their corresponding stream type.
/// Input precedes the stream in each variant so final cleanup runs first.
pub(crate) enum ViewResources {
    Window(Box<WindowView>),
    Desktop(Box<DesktopView>),
}

impl ViewResources {
    pub(crate) fn release_native(&mut self) -> Result<()> {
        self.release_all()
    }
    pub fn window(&self) -> Result<&WindowView> {
        match self {
            Self::Window(window) => Ok(window),
            Self::Desktop(_) => bail!("operation requires a window view"),
        }
    }

    pub fn window_mut(&mut self) -> Result<&mut WindowView> {
        match self {
            Self::Window(window) => Ok(window),
            Self::Desktop(_) => bail!("operation requires a window view"),
        }
    }

    pub fn keyboard_state(&self) -> anyremote_input::KeyboardState {
        match self {
            Self::Window(view) => {
                let mut state = view.input.keyboard_state();
                if state.epoch < view.input_epoch_floor {
                    state.epoch = view.input_epoch_floor;
                    state.synchronized = false;
                }
                state
            }
            Self::Desktop(view) => view.input.keyboard_state(),
        }
    }

    pub fn owns_button(&self, button: anyremote_input::Button) -> bool {
        match self {
            Self::Window(view) => view.input.owns_button(button),
            Self::Desktop(view) => view.input.owns_button(button),
        }
    }

    pub fn keyboard(
        &mut self,
        sequence: u64,
        events: &[anyremote_input::KeyboardEvent],
    ) -> Result<()> {
        match self {
            Self::Window(view) => {
                view.input.keyboard(sequence, events)?;
            }
            Self::Desktop(view) => {
                view.input.local_mut()?.keyboard(sequence, events)?;
            }
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        match self {
            Self::Window(view) => view.input.release_all().map_err(Into::into),
            Self::Desktop(view) => view.input.release_all(),
        }
    }

    pub fn trace(&self, stage: &str) {
        match self {
            Self::Window(view) => view.stream.trace(stage),
            Self::Desktop(view) => view.stream.trace(stage),
        }
    }

    /// Whether the current source lifetime ended and must be retired.
    pub fn invalidated(&mut self, revision: u64) -> Result<bool> {
        match self {
            Self::Window(view) => view.stream.invalidated(revision).map(|()| false),
            Self::Desktop(view) => Ok(view.stream.invalidated(revision)),
        }
    }

    pub fn request_keyframe(&mut self) {
        match self {
            Self::Window(view) => view.stream.request_keyframe(),
            Self::Desktop(view) => view.stream.request_keyframe(),
        }
    }

    pub fn refresh_frame(&mut self) {
        match self {
            Self::Window(view) => view.stream.refresh_frame(),
            Self::Desktop(view) => view.stream.refresh_frame(),
        }
    }

    pub fn last_mapping_id(&self) -> u64 {
        match self {
            Self::Window(view) => view.stream.last_mapping_id(),
            Self::Desktop(view) => view.stream.last_mapping_id(),
        }
    }

    pub fn sent(&mut self, delivered: bool) {
        match self {
            Self::Window(view) => view.stream.sent(delivered),
            Self::Desktop(view) => view.stream.sent(delivered),
        }
    }

    pub fn complete(
        &mut self,
        revision: u64,
        frame: VideoFrame,
    ) -> Result<Option<(ServerEvent, VideoFrame)>> {
        match self {
            Self::Window(view) => view.stream.complete(revision, frame),
            Self::Desktop(view) => view.stream.complete(revision, frame),
        }
    }
}

pub(crate) struct ActiveAttachment {
    pub identity: Attachment,
    pub view: ViewResources,
}

impl ActiveAttachment {
    pub fn broker_input(&self) -> Option<&BrokerInput> {
        match &self.view {
            ViewResources::Desktop(view) => match &view.input {
                DesktopInputOwner::Broker(input) => Some(input),
                DesktopInputOwner::Local(_) => None,
            },
            _ => None,
        }
    }

    pub fn input_snapshot(&self) -> Option<InputSnapshot> {
        if let Some(input) = self.broker_input() {
            return input.snapshot();
        }
        Some(InputSnapshot {
            keyboard: self.view.keyboard_state().into(),
            buttons: [
                Button::Left,
                Button::Right,
                Button::Middle,
                Button::X1,
                Button::X2,
            ]
            .into_iter()
            .filter(|button| self.view.owns_button((*button).into()))
            .collect(),
        })
    }

    pub fn begin_click(
        &mut self,
        sequence: u64,
        epoch: u64,
        mapping: u64,
        point: [i32; 2],
        button: anyremote_input::Button,
    ) -> Result<()> {
        match &mut self.view {
            ViewResources::Window(view) => {
                let (snapshot, point) = view.stream.pointer(mapping, point)?;
                view.input
                    .begin_click(sequence, epoch, &snapshot, point, button)?;
            }
            ViewResources::Desktop(view) => {
                let (snapshot, point) = view.stream.pointer(mapping, point)?;
                view.input.local_mut()?.begin_click(
                    sequence,
                    epoch,
                    &snapshot,
                    ScreenPoint {
                        x: point[0],
                        y: point[1],
                    },
                    button,
                )?;
            }
        }
        Ok(())
    }

    pub fn move_pointer(&mut self, epoch: u64, mapping: u64, point: [i32; 2]) -> Result<()> {
        match &mut self.view {
            ViewResources::Window(view) => {
                let idle = !anyremote_input::Button::ALL
                    .into_iter()
                    .any(|button| view.input.owns_button(button));
                let (snapshot, point) = if idle {
                    view.stream.wheel_pointer(mapping, point)?
                } else {
                    view.stream.pointer(mapping, point)?
                };
                view.input.move_pointer(epoch, &snapshot, point)?;
            }
            ViewResources::Desktop(view) => {
                let (snapshot, point) = view.stream.pointer(mapping, point)?;
                view.input.local_mut()?.move_pointer(
                    epoch,
                    &snapshot,
                    ScreenPoint {
                        x: point[0],
                        y: point[1],
                    },
                )?;
            }
        }
        Ok(())
    }

    pub fn button(
        &mut self,
        epoch: u64,
        mapping: u64,
        point: [i32; 2],
        button: anyremote_input::Button,
        down: bool,
    ) -> Result<()> {
        match &mut self.view {
            ViewResources::Window(view) => {
                if down {
                    let (snapshot, point) = view.stream.pointer(mapping, point)?;
                    view.input.button(epoch, &snapshot, point, button, true)?;
                } else {
                    view.input.release_button_with_endpoint(epoch, button, || {
                        let (surface, client) = view.stream.pointer(mapping, point).ok()?;
                        Some((
                            surface.id,
                            ScreenPoint {
                                x: surface.client.left.checked_add(client.x)?,
                                y: surface.client.top.checked_add(client.y)?,
                            },
                        ))
                    })?;
                }
            }
            ViewResources::Desktop(view) => {
                let input = view.input.local_mut()?;
                if down {
                    let (snapshot, point) = view.stream.pointer(mapping, point)?;
                    input.button(
                        epoch,
                        &snapshot,
                        ScreenPoint {
                            x: point[0],
                            y: point[1],
                        },
                        button,
                        true,
                    )?;
                } else {
                    input.release_button_with_endpoint(epoch, button, || {
                        let (snapshot, point) = view.stream.pointer(mapping, point).ok()?;
                        Some((
                            snapshot,
                            ScreenPoint {
                                x: point[0],
                                y: point[1],
                            },
                        ))
                    })?;
                }
            }
        }
        Ok(())
    }

    pub fn wheel(
        &mut self,
        epoch: u64,
        mapping: u64,
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
    ) -> Result<()> {
        match &mut self.view {
            ViewResources::Window(view) => {
                let (snapshot, point) = view.stream.wheel_pointer(mapping, point)?;
                view.input
                    .wheel(epoch, &snapshot, point, delta, horizontal)?;
            }
            ViewResources::Desktop(view) => {
                let (snapshot, point) = view.stream.pointer(mapping, point)?;
                view.input.local_mut()?.wheel(
                    epoch,
                    &snapshot,
                    ScreenPoint {
                        x: point[0],
                        y: point[1],
                    },
                    delta,
                    horizontal,
                )?;
            }
        }
        Ok(())
    }

    pub fn begin_pointer(
        &mut self,
        sequence: u64,
        epoch: u64,
        mapping: u64,
        device: anyremote_session::PointerDevice,
        contacts: &[anyremote_session::PointerContact],
    ) -> Result<()> {
        let native_device = convert_pointer_device(device);
        match &mut self.view {
            ViewResources::Window(view) => {
                let native = map_window_pointer_contacts(&view.stream, mapping, contacts)?;
                view.input
                    .begin_pointer(sequence, epoch, native_device, &native)?;
            }
            ViewResources::Desktop(view) => {
                let (snapshot, native) =
                    map_desktop_pointer_contacts(&view.stream, mapping, contacts)?;
                view.input.local_mut()?.begin_pointer(
                    sequence,
                    epoch,
                    &snapshot,
                    native_device,
                    &native,
                )?;
            }
        }
        Ok(())
    }

    pub fn pointer_frame(
        &mut self,
        epoch: u64,
        mapping: u64,
        device: anyremote_session::PointerDevice,
        contacts: &[anyremote_session::PointerContact],
    ) -> Result<()> {
        let native_device = convert_pointer_device(device);
        match &mut self.view {
            ViewResources::Window(view) => {
                let native = map_window_pointer_contacts(&view.stream, mapping, contacts)?;
                view.input.pointer_frame(epoch, native_device, &native)?;
            }
            ViewResources::Desktop(view) => {
                let (snapshot, native) =
                    map_desktop_pointer_contacts(&view.stream, mapping, contacts)?;
                view.input
                    .local_mut()?
                    .pointer_frame(epoch, &snapshot, native_device, &native)?;
            }
        }
        Ok(())
    }

    pub fn window_id(&self) -> Result<u64> {
        self.identity
            .target
            .window_id()
            .context("operation requires a window view")
    }

    pub fn release(&mut self, state: &mut SessionState, text: CleanupResult) -> CleanupResult {
        self.record_release(state, text, None)
    }

    /// A scope reduction may already have attempted the native release. Record
    /// that result once and let the normal cleanup scheduler resume ownership.
    pub(crate) fn record_release(
        &mut self,
        state: &mut SessionState,
        text: CleanupResult,
        native_error: Option<anyhow::Error>,
    ) -> CleanupResult {
        self.view.trace("input_release_begin");
        let cleanup = release_lease(state, self.identity.id, text, || match native_error {
            Some(error) => Err(error),
            None => self.view.release_all(),
        });
        self.view.trace("input_release_end");
        cleanup
    }

    /// Logical retirement precedes native cleanup. A pending cleanup continues
    /// to hold the lease after this controller transfers ownership to quarantine.
    pub fn retire(
        mut self,
        state: &mut SessionState,
        text: CleanupResult,
    ) -> Result<CleanupResult> {
        self.view.trace("retire_begin");
        state.detach(self.identity.connection_id, self.identity.id)?;
        let cleanup = self.release(state, text);
        self.view.trace("attachment_drop_begin");
        drop(self);
        Ok(cleanup)
    }
}

fn release_lease(
    state: &mut SessionState,
    attachment: u64,
    text: CleanupResult,
    release: impl FnOnce() -> Result<()>,
) -> CleanupResult {
    let mut held = matches!(state.snapshot().lease,
        LeaseState::Held { attachment: id } | LeaseState::Releasing { attachment: id } if id == attachment);
    let result = (|| -> Result<()> {
        if held {
            state.begin_release(attachment)?;
        }
        let native_res = release();
        if !held
            && (native_res.is_err() || !matches!(text, CleanupResult::Complete))
            && state.snapshot().lease == LeaseState::Available
        {
            state.hold_pending_cleanup(attachment)?;
            held = true;
        }
        native_res?;
        if held && matches!(text, CleanupResult::Complete) {
            state.confirm_released(attachment)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => text,
        Err(error) => CleanupResult::Pending {
            error: Failure {
                code: ErrorCode::CleanupPending,
                message: format!("{error:#}"),
            },
        },
    }
}

fn convert_pointer_device(
    device: anyremote_session::PointerDevice,
) -> anyremote_windows_control::SyntheticPointerDevice {
    match device {
        anyremote_session::PointerDevice::Touch => {
            anyremote_windows_control::SyntheticPointerDevice::Touch
        }
        anyremote_session::PointerDevice::Pen => {
            anyremote_windows_control::SyntheticPointerDevice::Pen
        }
    }
}

fn convert_pointer_phase(
    phase: anyremote_session::PointerPhase,
) -> anyremote_windows_control::PointerContactPhase {
    match phase {
        anyremote_session::PointerPhase::Hover => {
            anyremote_windows_control::PointerContactPhase::Hover
        }
        anyremote_session::PointerPhase::Down => {
            anyremote_windows_control::PointerContactPhase::Down
        }
        anyremote_session::PointerPhase::Update => {
            anyremote_windows_control::PointerContactPhase::Update
        }
        anyremote_session::PointerPhase::Up => anyremote_windows_control::PointerContactPhase::Up,
        anyremote_session::PointerPhase::Cancel => {
            anyremote_windows_control::PointerContactPhase::Cancel
        }
    }
}

fn map_window_pointer_contacts(
    stream: &WindowStream,
    mapping: u64,
    contacts: &[anyremote_session::PointerContact],
) -> Result<Vec<anyremote_windows_control::PointerContactInput>> {
    contacts
        .iter()
        .map(|contact| {
            let require_in_family = matches!(
                contact.phase,
                anyremote_session::PointerPhase::Down | anyremote_session::PointerPhase::Hover
            );
            let screen = stream.pointer_screen(mapping, contact.point, require_in_family)?;
            Ok(anyremote_windows_control::PointerContactInput {
                id: contact.id,
                phase: convert_pointer_phase(contact.phase),
                screen,
                contact_size: contact.contact_size,
                pressure: contact.pressure,
                tilt: contact.tilt,
                rotation: contact.rotation,
                pen_flags: contact.pen_flags,
            })
        })
        .collect()
}

fn map_desktop_pointer_contacts(
    stream: &DesktopStream,
    mapping: u64,
    contacts: &[anyremote_session::PointerContact],
) -> Result<(
    anyremote_windows_control::DisplaySnapshot,
    Vec<anyremote_windows_control::PointerContactInput>,
)> {
    let mut snapshot = None;
    let mut mapped = Vec::with_capacity(contacts.len());
    for contact in contacts {
        let require_inside = matches!(
            contact.phase,
            anyremote_session::PointerPhase::Down | anyremote_session::PointerPhase::Hover
        );
        let (snap, screen) = stream.pointer_contact(mapping, contact.point, require_inside)?;
        snapshot = Some(snap);
        mapped.push(anyremote_windows_control::PointerContactInput {
            id: contact.id,
            phase: convert_pointer_phase(contact.phase),
            screen: ScreenPoint {
                x: screen[0],
                y: screen[1],
            },
            contact_size: contact.contact_size,
            pressure: contact.pressure,
            tilt: contact.tilt,
            rotation: contact.rotation,
            pen_flags: contact.pen_flags,
        });
    }
    Ok((
        snapshot.context("pointer frame contained no contacts")?,
        mapped,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_view_cannot_let_another_controller_acquire_pending_ownership() {
        let mut state = SessionState::new(1).unwrap();
        let connection = state.connect("fixture".into()).unwrap();
        let a = state
            .attach(
                connection,
                anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 10,
                },
            )
            .unwrap();
        state.claim_control(connection, a.id).unwrap();
        state.detach(connection, a.id).unwrap();
        let failed = release_lease(&mut state, a.id, CleanupResult::Complete, || {
            anyhow::bail!("native UP failed")
        });
        assert!(matches!(failed, CleanupResult::Pending { .. }));
        assert!(state.snapshot().attachments.is_empty());
        let b = state
            .attach(
                connection,
                anyremote_session::ViewTarget::Desktop { display_id: 20 },
            )
            .unwrap();
        assert!(state.claim_control(connection, b.id).is_err());
        assert!(matches!(
            release_lease(&mut state, a.id, CleanupResult::Complete, || Ok(())),
            CleanupResult::Complete
        ));
        state.select(connection, b.id).unwrap();
        state.claim_control(connection, b.id).unwrap();
    }

    #[test]
    fn releasing_a_view_without_a_lease_still_cleans_native_state() {
        let mut state = SessionState::new(1).unwrap();
        let mut called = false;
        assert!(matches!(
            release_lease(&mut state, 1, CleanupResult::Complete, || {
                called = true;
                Ok(())
            }),
            CleanupResult::Complete
        ));
        assert!(called);
        assert_eq!(state.snapshot().lease, LeaseState::Available);
    }

    #[test]
    fn text_cleanup_does_not_delay_native_up_but_blocks_the_next_controller() {
        let mut state = SessionState::new(1).unwrap();
        let connection = state.connect("fixture".into()).unwrap();
        let a = state
            .attach(
                connection,
                anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 10,
                },
            )
            .unwrap();
        state.claim_control(connection, a.id).unwrap();
        let mut released = false;
        let cleanup = release_lease(
            &mut state,
            a.id,
            CleanupResult::Pending {
                error: Failure {
                    code: ErrorCode::CleanupPending,
                    message: "composition cancellation in flight".into(),
                },
            },
            || {
                released = true;
                Ok(())
            },
        );
        assert!(released);
        assert!(matches!(cleanup, CleanupResult::Pending { .. }));
        assert_eq!(
            state.snapshot().lease,
            LeaseState::Releasing { attachment: a.id }
        );
        let b = state
            .attach(
                connection,
                anyremote_session::ViewTarget::Desktop { display_id: 20 },
            )
            .unwrap();
        assert!(state.claim_control(connection, b.id).is_err());
        assert!(matches!(
            release_lease(&mut state, a.id, CleanupResult::Complete, || Ok(())),
            CleanupResult::Complete
        ));
        state.select(connection, b.id).unwrap();
        state.claim_control(connection, b.id).unwrap();
    }

    #[test]
    fn pending_viewport_cleanup_without_prior_input_lease_quarantines_until_confirmed() {
        let mut state = SessionState::new(1).unwrap();
        let connection = state.connect("fixture".into()).unwrap();
        let a = state
            .attach(
                connection,
                anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 10,
                },
            )
            .unwrap();
        // Detach before any input claimed the lease, while viewport restore is still pending.
        state.detach(connection, a.id).unwrap();
        let cleanup = release_lease(
            &mut state,
            a.id,
            CleanupResult::Pending {
                error: Failure {
                    code: ErrorCode::CleanupPending,
                    message: "restoring the source viewport".into(),
                },
            },
            || Ok(()),
        );
        assert!(matches!(cleanup, CleanupResult::Pending { .. }));
        assert_eq!(
            state.snapshot().lease,
            LeaseState::Releasing { attachment: a.id }
        );
        assert!(matches!(
            release_lease(&mut state, a.id, CleanupResult::Complete, || Ok(())),
            CleanupResult::Complete
        ));
        assert_eq!(state.snapshot().lease, LeaseState::Available);
    }

    #[test]
    fn pending_thread_drag_grace_keeps_original_deadline() {
        use std::time::Instant;

        let start = Instant::now();
        let mut slot = None;

        assert!(allows_pending_thread_drag_slot(slot, start));
        assert!(retain_pending_thread_drag_slot(&mut slot, start));
        assert!(allows_pending_thread_drag_slot(
            slot,
            start + THREAD_DRAG_GRACE - std::time::Duration::from_millis(1)
        ));
        // Repeated retention before expiry keeps the original deadline rather than extending it.
        assert!(retain_pending_thread_drag_slot(
            &mut slot,
            start + THREAD_DRAG_GRACE - std::time::Duration::from_millis(1)
        ));
        assert!(!allows_pending_thread_drag_slot(
            slot,
            start + THREAD_DRAG_GRACE
        ));
        assert!(!retain_pending_thread_drag_slot(
            &mut slot,
            start + THREAD_DRAG_GRACE
        ));
        assert!(slot.is_none());
    }
}
