//! Only report what the remote root actually did. A client-area press and
//! all of its input remain owned by the target APP, including a tab tear-out.
use super::*;
use anyremote_session::{Geometry, media::ViewMapping};
use anyremote_windows_control::WindowSnapshot;
use windows::Win32::UI::WindowsAndMessaging::{GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo};
#[path = "source_resize.rs"]
mod resize;
use resize::Motion;
#[path = "source_drag/deferred.rs"]
mod deferred;
pub(in crate::runtime) use deferred::awaiting_drop_target;
#[path = "source_drag/delivery.rs"]
mod delivery;
#[path = "source_drag/identity.rs"]
mod identity;
#[path = "source_drag/layout_capture.rs"]
mod layout_capture;
#[path = "source_drag/terminal_translation.rs"]
mod terminal_translation;
use delivery::{DeliveryLedger, MappedLanding, WorkspaceMotion};
use identity::{DeliveredPress, GestureIdentity};
use terminal_translation::{Progress, Submitted, TerminalTranslation};
#[cfg(test)]
#[path = "source_drag/point_tests.rs"]
mod point_tests;
#[cfg(test)]
#[path = "source_resize_tests.rs"]
mod tests;

/// Only modifier transitions from this press's keyboard epoch can change the
/// drag effect while retaining the pointer route.
fn drag_modifiers(
    command: &InputCommand,
    held: u64,
) -> Option<&[anyremote_session::KeyboardEvent]> {
    use anyremote_session::KeyboardEvent::KeyEvent;
    let InputCommand::Keyboard { events, .. } = command else {
        return None;
    };
    (!events.is_empty() && events.iter().all(|e| {
        matches!(e, KeyEvent { epoch, key, system: false, .. } if *epoch == held && key.is_drag_modifier())
    })).then_some(events)
}

fn anchored_client_point(
    anchor: [i32; 2],
    point: [i32; 2],
    down: [i32; 2],
    client: anyremote_windows_control::Rect,
) -> Result<anyremote_windows_control::ClientPoint> {
    let axis = |i: usize, lo: i32| -> Result<i32> {
        let desired = i64::from(anchor[i]) + i64::from(point[i]) - i64::from(down[i]);
        Ok(i32::try_from(desired - i64::from(lo))?)
    };
    Ok(anyremote_windows_control::ClientPoint {
        x: axis(0, client.left)?,
        y: axis(1, client.top)?,
    })
}

pub(super) fn gui_thread_info(thread: u32) -> windows::core::Result<GUITHREADINFO> {
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_TIMEOUT},
        System::Threading::{
            OpenThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SYNCHRONIZE, WaitForSingleObject,
        },
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    };
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only thread queue inspection into caller-owned storage.
    match unsafe { GetGUIThreadInfo(thread, &mut gui) } {
        Ok(()) => Ok(gui),
        Err(err)
            if thread != 0
                && err.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
        {
            // SAFETY: check whether the console client thread is alive before consulting thread 0.
            let Ok(handle) = (unsafe {
                OpenThread(
                    THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE,
                    false,
                    thread,
                )
            }) else {
                return Err(err);
            };
            let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
            let _ = unsafe { CloseHandle(handle) };
            if !alive {
                return Err(err);
            }
            let mut fg = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: query foreground queue (used by conhost.exe for ConsoleWindowClass).
            let fg_hwnd = unsafe { GetForegroundWindow() };
            if unsafe { GetGUIThreadInfo(0, &mut fg) }.is_ok()
                && [
                    fg.hwndActive,
                    fg.hwndFocus,
                    fg.hwndCapture,
                    fg.hwndMoveSize,
                    fg.hwndMenuOwner,
                    fg_hwnd,
                ]
                .into_iter()
                .any(|h| !h.0.is_null() && unsafe { GetWindowThreadProcessId(h, None) } == thread)
            {
                Ok(fg)
            } else {
                Ok(gui)
            }
        }
        Err(err) => Err(err),
    }
}

fn native_loop(
    target: &TrackedWindow,
    snapshot: &WindowSnapshot,
) -> std::result::Result<GUITHREADINFO, &'static str> {
    let gui = gui_thread_info(snapshot.thread_id).map_err(|_| "GUI thread unavailable")?;
    if !gui.flags.contains(GUI_INMOVESIZE) {
        return Err("no native move/size loop");
    }
    if gui.hwndMoveSize != target.hwnd() {
        return Err("another window owns the move/size loop");
    }
    target.validate().map_err(|_| "root identity changed")?;
    Ok(gui)
}

/// A composed frame can contain an owned popup alongside the root. Only
/// continue the root's press at a point actually routed to it or its child.
fn check_point_on_root(
    target: &TrackedWindow,
    current: &WindowSnapshot,
    screen: [i32; 2],
) -> Result<()> {
    #[derive(Debug, PartialEq)]
    enum Relation {
        None,
        Root,
        Child,
        Other,
    }
    let hwnd = target.hwnd();
    let [x, y] = screen;
    let relation = |candidate: HWND| {
        if candidate.0.is_null() {
            Relation::None
        } else if candidate == hwnd {
            Relation::Root
        }
        // SAFETY: value-only relationship check on the input desktop.
        else if unsafe { IsChild(hwnd, candidate).as_bool() } {
            Relation::Child
        } else {
            Relation::Other
        }
    };
    let _dpi = native::PhysicalPixels::new()?;
    let hit = relation(window_at_pixel(hwnd, POINT { x, y }));
    let capture = |thread| -> Result<_> {
        let gui = gui_thread_info(thread)?;
        Ok((
            relation(gui.hwndCapture),
            gui.flags.contains(GUI_INMOVESIZE) && gui.hwndMoveSize == hwnd,
        ))
    };
    let (source, root_loop) = capture(current.thread_id)?;
    let (foreground, _) = capture(0)?;
    let inside = current.client.contains(x, y);
    ensure!(
        inside
            && matches!(hit, Relation::Root | Relation::Child)
            && source != Relation::Other
            && foreground != Relation::Other,
        "client={inside},hit={hit:?},capture={source:?}/{foreground:?},root_loop={root_loop}"
    );
    target.validate()?;
    Ok(())
}

struct Press {
    identity: GestureIdentity,
    layout: Option<layout_capture::LandingGrant>,
    original: WindowSnapshot,
    anchor: [i32; 2],
    follow_root: bool,
    follow_maximized_caption: bool,
    observe_resize: bool,
    caption_origin: bool,
    motion: Motion,
    delivery: DeliveryLedger,
}

/// A native DOWN exists, but its gesture owner could not be installed. The
/// caller must reject the request and report the actual cleanup result.
#[derive(Debug)]
pub(in crate::runtime) struct PromotionFailure {
    pub(in crate::runtime) error: anyhow::Error,
    pub(in crate::runtime) cleanup: CleanupResult,
}

fn caption_translation_agrees(
    anchor: [i32; 2],
    original: anyremote_windows_control::Rect,
    submitted: anyremote_windows_control::ScreenPoint,
    current: anyremote_windows_control::Rect,
) -> bool {
    let req_dx = i64::from(submitted.x) - i64::from(anchor[0]);
    let req_dy = i64::from(submitted.y) - i64::from(anchor[1]);
    if req_dx == 0 && req_dy == 0 {
        return false;
    }

    let act_dx = i64::from(current.left) - i64::from(original.left);
    let act_dy = i64::from(current.top) - i64::from(original.top);
    let axis_ok = |req: i64, act: i64| (req >= 0 && act >= -4) || (req <= 0 && act <= 4);
    let axis_moved = |req: i64, act: i64| (req > 0 && act > 0) || (req < 0 && act < 0);

    axis_ok(req_dx, act_dx)
        && axis_ok(req_dy, act_dy)
        && (axis_moved(req_dx, act_dx) || axis_moved(req_dy, act_dy))
}

impl Press {
    /// Called only while input still owns this press and the same root is in
    /// its native move loop. A child caption can also belong to a tab or pane.
    fn caption_feedback(&self, current: &WindowSnapshot, capture: HWND) -> bool {
        self.caption_origin
            && capture == self.original.hwnd
            && resize::same_frame(&self.original, current)
            && self.original.layout_matches(current)
            && current.window != self.original.window
            && current.position_revision > self.original.position_revision
            && self.delivery.source().is_some_and(|sent| {
                caption_translation_agrees(
                    self.anchor,
                    self.original.window,
                    sent.point,
                    current.window,
                )
            })
    }

    fn released(
        &self,
        up: RequestId,
        current: WindowSnapshot,
        motion: Motion,
        capture: HWND,
        now: Instant,
    ) -> Option<Released> {
        // A confirmed root move/size loop can briefly have no capture. This
        // only attributes a later frame to a MOVE already submitted. Actual
        // input outside the client still requires the live root capture.
        let terminal = if (capture.0.is_null() || capture == current.hwnd)
            && !matches!(motion, Motion::Resizing(_))
        {
            if self
                .delivery
                .source()
                .is_some_and(|s| s.position_aba(&current))
            {
                return None;
            }
            self.delivery
                .source()
                .and_then(|s| TerminalTranslation::new(self, s, &current))
        } else {
            None
        };
        if motion == Motion::Undecided && terminal.is_none() {
            return None;
        }
        Some(Released {
            identity: self.identity,
            up,
            motion,
            measured: current,
            terminal,
            measured_delivered: false,
            at: now,
        })
    }

    fn observed(&self, view: &WindowView, current: &WindowSnapshot) -> Option<Motion> {
        self.observed_native(view, current)
            .map(|(motion, _)| motion)
    }

    fn observed_native(
        &self,
        view: &WindowView,
        current: &WindowSnapshot,
    ) -> Option<(Motion, HWND)> {
        let keys = view.input.keyboard_state();
        if !self.follow_root
            || !keys.synchronized
            || keys.epoch != self.identity.epoch()
            || !view.input.owns_button(anyremote_input::Button::Left)
        {
            return None;
        }
        let gui = native_loop(&view.target, current).ok()?;
        self.motion
            .observe(&self.original, current, self.observe_resize)
            .map(|motion| (motion, gui.hwndCapture))
    }

    /// True once a held drag on a maximized window transitions that same root
    /// out of maximized state directly into its native `GUI_INMOVESIZE` move
    /// loop, allowing the client to restore and hand off seamlessly in one step.
    fn maximized_caption_handoff(&self, view: &WindowView, current: &WindowSnapshot) -> bool {
        if !self.follow_maximized_caption || !self.original.maximized || current.maximized {
            return false;
        }
        let keys = view.input.keyboard_state();
        if !keys.synchronized
            || keys.epoch != self.identity.epoch()
            || !view.input.owns_button(anyremote_input::Button::Left)
        {
            return false;
        }
        if current.id != self.original.id
            || current.hwnd != self.original.hwnd
            || current.owner != self.original.owner
            || !current.foreground
            || !current.visible
            || !current.enabled
            || current.minimized
            || current.client.width() == 0
            || current.client.height() == 0
        {
            return false;
        }
        native_loop(&view.target, current).is_ok_and(|gui| gui.hwndCapture == current.hwnd)
    }
}

struct Released {
    identity: GestureIdentity,
    up: RequestId,
    motion: Motion,
    measured: WindowSnapshot,
    terminal: Option<TerminalTranslation>,
    measured_delivered: bool,
    at: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlacementConsumer {
    Directory,
    Picture,
}

impl Released {
    const LIFETIME: Duration = Duration::from_secs(1);

    /// A location event can arrive after UP. The capture must still reproduce
    /// the measured lifetime, every edge and both geometry revisions. Expire
    /// passively so a much later frame cannot complete an old local gesture.
    fn matches(&self, current: &WindowSnapshot, now: Instant) -> bool {
        now.saturating_duration_since(self.at) <= Self::LIFETIME
            && self.measured.layout_matches(current)
            && self.measured.position_revision == current.position_revision
            && self.measured.window == current.window
            && self.measured.owner == current.owner
            && current.foreground
            && current.visible
            && current.enabled
            && !current.minimized
            && !current.maximized
    }

    /// A successful UP must have ended button ownership without losing the
    /// input epoch. Never turn cleanup, a failed UP or a new press into proof
    /// of the old gesture's final frame. Each receipt identifies only one kind.
    fn tags(
        &self,
        current: &WindowSnapshot,
        now: Instant,
        keys: &anyremote_input::KeyboardState,
        owns_left: bool,
    ) -> Option<(Option<RequestId>, Option<RequestId>)> {
        if !keys.synchronized
            || keys.epoch != self.identity.epoch()
            || owns_left
            || !self.matches(current, now)
        {
            return None;
        }
        match self.motion {
            Motion::Translating => Some((Some(self.identity.hit()), None)),
            Motion::Resizing(_) => Some((None, Some(self.identity.hit()))),
            Motion::Undecided => None,
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) offered: Option<Offer>,
    active: Option<Press>,
    released: Option<Released>,
    pending: Option<deferred::Pending>,
    pub(super) shield: crate::native::StageShield,
}

impl State {
    pub(super) fn invalidate(&mut self) {
        self.offered = None;
        self.active = None;
        self.released = None;
        self.pending = None;
        self.shield.hide();
    }

    /// A hover or an outstanding hit query has no bound gesture to preserve.
    fn observation_binding(
        &self,
        now: Instant,
    ) -> Option<(GestureIdentity, &WindowSnapshot, bool)> {
        if let Some(press) = &self.active {
            return Some((press.identity, &press.original, true));
        }
        let last = self.released.as_ref()?;
        (now.saturating_duration_since(last.at) <= Released::LIFETIME).then_some((
            last.identity,
            &last.measured,
            false,
        ))
    }

    pub(super) fn clear_released(&mut self) {
        self.released = None;
    }

    fn prepare_release(&mut self, connection: u64, req: &InputRequest) -> Option<&Press> {
        let InputCommand::Button {
            down: false,
            button: anyremote_session::Button::Left,
            epoch,
            ..
        } = req.command
        else {
            return None;
        };
        let press = self.active.as_ref()?;
        if req.validate().is_err()
            || press.identity.epoch() != epoch
            || press.identity.connection() != connection
            || press.identity.attachment() != req.attachment
            || req
                .observe_root_drag
                .is_some_and(|hit| hit != press.identity.hit())
        {
            return None;
        }
        self.released = None;
        Some(press)
    }

    fn record_released_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
        applied: bool,
        input: Option<(&anyremote_input::KeyboardState, bool)>,
    ) {
        let Some(last) = &self.released else {
            return;
        };
        if connection != last.identity.connection() || req.attachment != last.identity.attachment()
        {
            return;
        }
        let still_released = input.is_some_and(|(keys, owns_left)| {
            keys.synchronized && keys.epoch == last.identity.epoch() && !owns_left
        });
        let measured_up = req.id == last.up
            && matches!(req.command, InputCommand::Button {
                epoch, button: anyremote_session::Button::Left, down: false, ..
            } if epoch == last.identity.epoch());
        let hover = req.observe_root_drag.is_none()
            && matches!(req.command, InputCommand::PointerMove { epoch, .. } if epoch == last.identity.epoch());
        if !still_released || measured_up && !applied || applied && !measured_up && !hover {
            // Actual cleanup/epoch changes always end the proof. A failed
            // unrelated request cannot do so merely by reaching this callback;
            // ordinary post-UP hover also leaves the measured final frame due.
            self.clear_released();
        }
    }

    fn take_released_tags(
        &mut self,
        current: &WindowSnapshot,
        frame: &Geometry,
        now: Instant,
        keys: &anyremote_input::KeyboardState,
        owns_left: bool,
    ) -> Option<(Option<RequestId>, Option<RequestId>)> {
        self.released_tags(
            current,
            frame,
            now,
            keys,
            owns_left,
            PlacementConsumer::Picture,
        )
    }

    fn released_tags(
        &mut self,
        current: &WindowSnapshot,
        frame: &Geometry,
        now: Instant,
        keys: &anyremote_input::KeyboardState,
        owns_left: bool,
        consumer: PlacementConsumer,
    ) -> Option<(Option<RequestId>, Option<RequestId>)> {
        let released = self.released.as_mut()?;
        if let Some(terminal) = &mut released.terminal {
            if !keys.synchronized
                || keys.epoch != released.identity.epoch()
                || owns_left
                || now.saturating_duration_since(released.at) > Released::LIFETIME
            {
                self.released = None;
                return None;
            }
            match terminal.observe(current) {
                Progress::Rejected => {
                    self.released = None;
                    return None;
                }
                Progress::Waiting => {
                    // Preserve the old contract for an already measured UP
                    // position (including native limits/snaps), without spending
                    // the distinct strict endpoint on that intermediate frame.
                    let tags = released.tags(current, now, keys, owns_left);
                    if (!released.measured_delivered || consumer == PlacementConsumer::Directory)
                        && tags.is_some()
                        && *frame == crate::window_stream::geometry(current, frame.capture_origin)
                    {
                        if consumer == PlacementConsumer::Picture {
                            released.measured_delivered = true;
                        }
                        return tags;
                    }
                    return None;
                }
                Progress::Arrived => {
                    released.measured = current.clone();
                    released.motion = Motion::Translating;
                    released.terminal = None;
                }
            }
        }
        let tags = self.released.as_ref()?.tags(current, now, keys, owns_left);
        if tags.is_none() {
            // A changed native root, focus, epoch or release state ends the
            // proof. A later return to the old shape cannot re-arm it.
            self.released = None;
            return None;
        }
        if *frame != crate::window_stream::geometry(current, frame.capture_origin) {
            // A frame queued before UP is not a new native observation. Keep
            // the still-valid receipt for the first matching frame, without
            // extending its original deadline or delaying the button UP.
            return None;
        }
        if consumer == PlacementConsumer::Picture {
            self.released = None;
        }
        tags
    }
}

impl Runtime {
    /// Annotate a real directory observation for the controller which owns
    /// the press. Consuming a video mapping and updating placement are independent.
    pub(in crate::runtime) fn directory_translation(
        &mut self,
        connection: u64,
        window: &anyremote_session::WindowInfo,
    ) -> Option<anyremote_session::RootTranslation> {
        let drag = &self.hit_tests.drag;
        let identity = drag
            .active
            .as_ref()
            .map(|p| p.identity)
            .or_else(|| drag.released.as_ref().map(|p| p.identity))?;
        let active = self.active.as_ref()?;
        if connection != identity.connection()
            || identity.attachment() != active.identity.id
            || self
                .state
                .require_control(connection, identity.attachment())
                .is_err()
            || identity.root().value() != window.window_id
            || !self.authority.allowed()
            || !self.ordinary_desktop_ready()
            || self.viewport.busy()
            || !window.foreground
            || !window.enabled
            || !window.visible
            || window.minimized
        {
            return None;
        }
        let view = active.view.window().ok()?;
        let current = view.target.snapshot().ok()?;
        if current.id.value() != window.window_id
            || window.geometry
                != crate::window_stream::geometry(&current, window.geometry.capture_origin)
        {
            return None;
        }
        let drag = &mut self.hit_tests.drag;
        let caption_drag = if let Some(press) = &drag.active {
            // SAFETY: read the physical button only. No cleanup or button event
            // is sent if the observation is late or the desktop has changed.
            let lbutton_down = unsafe {
                use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
                GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
            };
            if let Some((motion, capture)) = press.observed_native(view, &current) {
                if motion != Motion::Translating {
                    return None;
                }
                press.caption_feedback(&current, capture) && lbutton_down
            } else if press.maximized_caption_handoff(view, &current) && lbutton_down {
                true
            } else {
                return None;
            }
        } else {
            let (position, _) = drag.released_tags(
                &current,
                &window.geometry,
                Instant::now(),
                &view.input.keyboard_state(),
                view.input.owns_button(anyremote_input::Button::Left),
                PlacementConsumer::Directory,
            )?;
            position?;
            false
        };
        Some(anyremote_session::RootTranslation {
            attachment: identity.attachment(),
            press: identity.hit(),
            caption_drag,
        })
    }

    /// A short native move may have ended before either the directory or WGC
    /// announces its last position. Sample it at the release/next-hit boundary.
    pub(in crate::runtime) fn publish_released_translation(&mut self, connection: u64) {
        let Some(last) = self.hit_tests.drag.released.as_ref() else {
            return;
        };
        if last.identity.connection() != connection
            || Instant::now().saturating_duration_since(last.at) > Released::LIFETIME
        {
            return;
        }
        let Some(view) = self
            .active
            .as_ref()
            .filter(|a| a.identity.id == last.identity.attachment())
            .and_then(|a| a.view.window().ok())
        else {
            return;
        };
        let Ok(snapshot) = view.target.snapshot() else {
            return;
        };
        let Ok(window) = self.info(&view.target, &snapshot) else {
            return;
        };
        if let Some(tag) = self.directory_translation(connection, &window) {
            self.control_event(
                connection,
                ServerEvent::WindowChanged {
                    window,
                    root_translation: Some(tag),
                },
            );
        }
    }
    pub(in crate::runtime) fn report_drag_failure(
        &self,
        connection: u64,
        request: &InputRequest,
        error: &anyhow::Error,
    ) {
        let InputCommand::PointerMove {
            mapping_id, epoch, ..
        } = request.command
        else {
            return;
        };
        if let Some(press) = &self.hit_tests.drag.active
            && press.identity.connection() == connection
            && press.identity.attachment() == request.attachment
            && request.observe_root_drag == Some(press.identity.hit())
            && epoch == press.identity.epoch()
        {
            // record_drag_input clears this press after the failure. Log the
            // first cause without reading another HWND or recording the point.
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "held_motion_rejected", "connection_id": connection,
                    "attachment": request.attachment, "request_id": request.id,
                    "hit_request_id": press.identity.hit(), "down_request_id": press.identity.down(),
                    "mapping_id": mapping_id,
                    "error": error.to_string(),
                })
            );
        }
    }

    /// The native UP is independent of video delivery. Save at most one
    /// measured resize or translation, or the strict endpoint of the last
    /// applied MOVE when its native root loop has not processed that MOVE yet.
    pub(in crate::runtime) fn measure_released_motion(
        &mut self,
        connection: u64,
        req: &InputRequest,
    ) {
        if self.viewport.busy() || !self.authority.allowed() {
            return;
        }
        let Some(press) = self.hit_tests.drag.prepare_release(connection, req) else {
            return;
        };
        let Some(active) = self
            .active
            .as_ref()
            .filter(|a| a.identity.id == req.attachment && a.identity.connection_id == connection)
        else {
            return;
        };
        let Ok(view) = active.view.window() else {
            return;
        };
        let Ok(current) = view.target.snapshot() else {
            return;
        };
        if let Some((motion, capture)) = press.observed_native(view, &current) {
            self.hit_tests.drag.released =
                press.released(req.id, current, motion, capture, Instant::now());
        }
    }

    pub(in crate::runtime) fn record_drag_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
        applied: bool,
        delivered: Option<DeliveredPress>,
    ) -> std::result::Result<(), PromotionFailure> {
        if self.hit_tests.drag.released.as_ref().is_some_and(|last| {
            last.identity.connection() == connection && last.identity.attachment() == req.attachment
        }) {
            let input = self
                .active
                .as_ref()
                .filter(|active| {
                    active.identity.id == req.attachment
                        && active.identity.connection_id == connection
                })
                .map(|active| {
                    (
                        active.view.keyboard_state(),
                        active.view.owns_button(anyremote_input::Button::Left),
                    )
                });
            self.hit_tests.drag.record_released_input(
                connection,
                req,
                applied,
                input.as_ref().map(|(keys, left)| (keys, *left)),
            );
        }
        {
            let state = &mut self.hit_tests.drag;
            if let Some(press) = &state.active
                && press.identity.connection() == connection
                && press.identity.attachment() == req.attachment
            {
                let continues = matches!(req.command, InputCommand::PointerMove { .. })
                    || drag_modifiers(&req.command, press.identity.epoch()).is_some();
                if !applied || !continues {
                    state.active = None;
                    if !applied || !matches!(req.command, InputCommand::Button { down: false, .. })
                    {
                        state.shield.hide();
                    }
                }
            }
        }
        let Some(delivered) = delivered else {
            return Ok(());
        };
        let identity = delivered.identity();
        if !applied
            || identity.down() != req.id
            || identity.connection() != connection
            || identity.attachment() != req.attachment
            || req.observe_root_drag != Some(identity.hit())
        {
            return Err(self
                .fail_delivered_promotion("delivered press does not match the accepted request"));
        }
        let offered = self.hit_tests.drag.offered.take();
        let Some(Offer {
            workspace,
            layout_generation: _,
            query,
            original,
            anchor,
            caption_child,
        }) = offered
        else {
            return Err(self.fail_delivered_promotion("delivered press lost its root drag offer"));
        };
        if query != identity.query() {
            return Err(self.fail_delivered_promotion(
                "delivered press no longer matches its root drag offer",
            ));
        }
        let was_front = original.foreground;
        let original = if was_front {
            original
        } else {
            let Some(now) = self
                .active
                .as_ref()
                .and_then(|a| a.view.window().ok())
                .and_then(|v| v.target.snapshot().ok())
                .filter(|s| {
                    workspace.is_some()
                        && matches!(req.command, InputCommand::BeginClick { .. })
                        && s.foreground
                        && crate::window_stream::same_landing(&original, s)
                })
            else {
                return Err(self.fail_delivered_promotion(
                    "delivered press did not establish the offered source root",
                ));
            };
            now
        };
        // A successful BeginClick can establish the same foreground root as a
        // warm DOWN. Native move/size and capture are still checked on each
        // MOVE before following its window. Drag modifiers (Shift/Ctrl) held on
        // a confirmed child HTCAPTION still enter a native top-level move loop.
        let drag_keys_only = self.active.as_ref().is_some_and(|a| {
            let pressed = &a.view.keyboard_state().pressed;
            pressed.is_empty()
                || pressed
                    .iter()
                    .all(|key| anyremote_session::KeyIdentity::from(*key).is_drag_modifier())
        });
        let follow_root = !original.maximized
            && self.active.as_ref().is_some_and(|a| {
                let pressed = &a.view.keyboard_state().pressed;
                pressed.is_empty() || (caption_child.is_some() && drag_keys_only)
            });
        let follow_maximized_caption = original.maximized && drag_keys_only;
        if let Some(workspace) = &workspace
            && let Some(view) = self.active.as_mut().and_then(|a| a.view.window_mut().ok())
        {
            workspace.bind_interruption(&mut view.input, identity.epoch(), &original);
        }
        self.hit_tests.drag.active = Some(Press {
            identity,
            layout: (identity.layout_generation().is_some() || workspace.is_some()).then(|| {
                let generation = if identity.presented_landings() && workspace.is_some() {
                    None
                } else {
                    identity.layout_generation()
                };
                layout_capture::LandingGrant::new(generation, workspace)
            }),
            original,
            anchor,
            follow_root,
            follow_maximized_caption,
            observe_resize: req.observe_root_resize,
            caption_origin: caption_child.is_some(),
            motion: Motion::Undecided,
            delivery: DeliveryLedger::default(),
        });
        Ok(())
    }

    fn fail_delivered_promotion(&mut self, message: &'static str) -> PromotionFailure {
        self.hit_tests.invalidate_drag();
        let cleanup = self.release_view();
        PromotionFailure {
            error: anyhow::anyhow!(message),
            cleanup,
        }
    }

    pub(in crate::runtime) fn mark_root_drag(&mut self, connection: u64, event: &mut ServerEvent) {
        let ServerEvent::Mapping {
            attachment,
            mapping:
                ViewMapping::Window {
                    window_id,
                    geometry,
                    surfaces,
                },
            root_drag,
            root_resize,
            ..
        } = event
        else {
            return;
        };
        let state = &mut self.hit_tests.drag;
        let identity = if let Some(press) = &state.active {
            press.identity
        } else if let Some(last) = &state.released {
            last.identity
        } else {
            return;
        };
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if connection != identity.connection()
            || *attachment != identity.attachment()
            || identity.attachment() != active.identity.id
            || *window_id != identity.root().value()
            || !self.authority.allowed()
            || self.viewport.busy()
            || !surfaces
                .iter()
                .any(|s| s.window_id == identity.root().value() && s.foreground && s.enabled)
        {
            return;
        }
        let Ok(view) = active.view.window() else {
            return;
        };
        let Ok(current) = view.target.snapshot() else {
            return;
        };
        if let Some(press) = &mut state.active {
            if !current.foreground
                || !current.visible
                || !current.enabled
                || current.minimized
                || current.maximized
                || *geometry != crate::window_stream::geometry(&current, geometry.capture_origin)
            {
                return;
            }
            if let Some(motion) = press.observed(view, &current) {
                press.motion = motion;
                if matches!(motion, Motion::Resizing(_)) {
                    *root_resize = Some(identity.hit());
                } else {
                    *root_drag = Some(identity.hit());
                }
            }
        } else {
            let keys = view.input.keyboard_state();
            if let Some((drag, resize)) = state.take_released_tags(
                &current,
                geometry,
                Instant::now(),
                &keys,
                view.input.owns_button(anyremote_input::Button::Left),
            ) {
                *root_drag = drag;
                *root_resize = resize;
            }
        }
    }

    pub(in crate::runtime) fn anchored_drag_motion(
        &mut self,
        connection: u64,
        req: &InputRequest,
    ) -> Result<()> {
        let InputCommand::PointerMove {
            epoch,
            mapping_id,
            point,
        } = &req.command
        else {
            anyhow::bail!("expected held motion")
        };
        let press = self
            .hit_tests
            .drag
            .active
            .as_mut()
            .context("root drag has expired")?;
        let q = press.identity.query();
        let original = &press.original;
        ensure!(
            q.connection == connection
                && q.attachment == req.attachment
                && Some(q.request) == req.observe_root_drag
                && press.identity.epoch() == *epoch
                && *mapping_id >= q.mapping,
            "stale root press"
        );
        let active = self.active.as_mut().context("inactive source drag")?;
        let view = active.view.window_mut()?;
        ensure!(
            view.target.id() == original.id
                && view.input.owns_button(anyremote_input::Button::Left),
            "source no longer owns the press"
        );
        let current = deferred::prewrite_read(|| view.target.snapshot())?;
        let sibling_state = view
            .input
            .sibling_move_handoff_state(&current)
            .map_err(anyhow::Error::from)?;
        let sibling_active = matches!(
            sibling_state,
            Some(anyremote_windows_control::SiblingMoveHandoff::Active(_))
        );
        let sibling_pending = match sibling_state {
            Some(anyremote_windows_control::SiblingMoveHandoff::Pending(hwnd)) => {
                view.retain_pending_sibling_handoff(hwnd, Instant::now())
            }
            Some(anyremote_windows_control::SiblingMoveHandoff::Active(_)) => {
                view.pending_sibling_handoff = None;
                false
            }
            None => false,
        };
        if press.maximized_caption_handoff(view, &current) {
            // The remote window just un-maximized directly into a native
            // top-level move loop; keep this press active so the imminent
            // WindowChanged notification delivers `caption_drag: true` for
            // seamless local handoff.
            return Ok(());
        }
        ensure!(
            (current.foreground || sibling_active || sibling_pending)
                && current.visible
                && current.enabled
                && !current.minimized
                && current.maximized == original.maximized,
            "source drag target changed"
        );
        if sibling_pending {
            ensure!(
                !matches!(press.motion, Motion::Resizing(_)) && original.layout_matches(&current),
                "source geometry changed before sibling handoff"
            );
            return Err(deferred::awaiting_observation());
        }
        if sibling_active {
            ensure!(
                !matches!(press.motion, Motion::Resizing(_)) && original.layout_matches(&current),
                "source geometry changed before sibling handoff"
            );
            let p = anchored_client_point(press.anchor, *point, q.point, current.client)?;
            let screen = anyremote_windows_control::ScreenPoint {
                x: i32::try_from(i64::from(current.client.left) + i64::from(p.x))?,
                y: i32::try_from(i64::from(current.client.top) + i64::from(p.y))?,
            };
            return match view
                .input
                .try_move_sibling_handoff(*epoch, &current, screen)?
            {
                Some(delivered) => {
                    press.delivery.record_sibling(delivered);
                    Ok(())
                }
                None => Err(deferred::awaiting_observation()),
            };
        }
        let gui = press
            .follow_root
            .then(|| native_loop(&view.target, &current).ok())
            .flatten();
        if gui.is_some() {
            press.motion = press
                .motion
                .observe(original, &current, press.observe_resize)
                .context("source move/size geometry changed outside the press")?;
        } else {
            ensure!(
                !matches!(press.motion, Motion::Resizing(_)) && original.layout_matches(&current),
                "source no longer owns the resize"
            );
        }
        let root_captured = gui
            .as_ref()
            .is_some_and(|g| g.hwndCapture == view.target.hwnd());
        let p = anchored_client_point(press.anchor, *point, q.point, current.client)?;
        let translating = matches!(press.motion, Motion::Translating);
        let location_check = view
            .stream
            .drag_scene(
                crate::window_stream::HeldFrame {
                    id: *mapping_id,
                    accepted_origin: (*mapping_id == q.mapping).then_some(original),
                    captured_translation: root_captured
                        && translating
                        && original.position_revision < current.position_revision,
                },
                &current,
                p,
                |screen| check_point_on_root(&view.target, &current, screen),
                |earlier| {
                    gui.is_some() && press.motion.admits(original, earlier, &current)
                        || root_captured
                            && resize::capture_keeps_mapping(original, earlier, &current)
                },
            )
            .map_err(deferred::prewrite_error)?;
        // Keep the original intent through the controller's actual capture
        // decision. A system handoff must not inherit a fitted window position.
        let delivered = if let Some(presented) = location_check {
            let grip = anchored_client_point(press.anchor, q.point, q.point, original.client)?;
            view.input
                .try_translate_from_captured_frame(*epoch, presented, &current, p, grip)?
        } else if root_captured && (translating || press.observe_resize) {
            let grip = translating
                .then(|| anchored_client_point(press.anchor, q.point, q.point, original.client))
                .transpose()?;
            view.input
                .try_move_held_window_on_screen(*epoch, &current, p, grip)?
        } else {
            use anyremote_windows_control::SourcePointerMove;
            match view
                .input
                .try_move_held_pointer_in_source(*epoch, &current, p)?
            {
                SourcePointerMove::OutsideSource => {
                    // An ordered boundary sample owns no submitted native endpoint.
                    if press.delivery.source().is_some() {
                        crate::diagnostic!(
                            "{}",
                            serde_json::json!({
                                "event": "drag_left_source", "attachment": req.attachment,
                                "request_id": req.id, "hit": q.request,
                            })
                        );
                    }
                    press.delivery.clear();
                    return Ok(());
                }
                SourcePointerMove::Submitted(point) => Some(point),
                SourcePointerMove::AwaitingObservation => None,
            }
        };
        match delivered {
            Some(delivered) => {
                press
                    .delivery
                    .record_source(Submitted::applied(&current, delivered));
                Ok(())
            }
            None => Err(deferred::awaiting_observation()),
        }
    }
}
