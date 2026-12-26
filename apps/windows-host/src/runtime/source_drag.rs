//! Only report what the remote root actually did. A client-area press and
//! all of its input remain owned by the target APP, including a tab tear-out.
use super::*;
use anyremote_session::{Geometry, media::ViewMapping};
use anyremote_windows_control::{ScreenPoint, ThreadDragOwner, WindowSnapshot};
use windows::Win32::UI::WindowsAndMessaging::{GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo};

/// Retries a read-only `TrackedWindow::snapshot()` across transient `StateChanged`
/// races during continuous drag motion so read-only state queries never spuriously
/// report `false` / `None` on a concurrent `EVENT_OBJECT_LOCATIONCHANGE`.
pub(in crate::runtime) fn live_snapshot_retry(
    target: &TrackedWindow,
) -> std::result::Result<WindowSnapshot, anyremote_windows_control::Error> {
    for attempt in 0..4 {
        match target.snapshot() {
            Err(anyremote_windows_control::Error::StateChanged) if attempt < 3 => continue,
            other => return other,
        }
    }
    unreachable!()
}

/// Retries a read-only `InputController::thread_drag_owner()` query across
/// transient `StateChanged` races (e.g. a sibling window destroying itself
/// during re-dock) so read-only scope/routing queries never transiently lose
/// ownership.
pub(in crate::runtime) fn thread_drag_owner_retry(
    input: &anyremote_windows_control::InputController,
    original: &WindowSnapshot,
    current: &WindowSnapshot,
) -> std::result::Result<Option<ThreadDragOwner>, anyremote_windows_control::Error> {
    for attempt in 0..4 {
        match input.thread_drag_owner(original, current) {
            Err(anyremote_windows_control::Error::StateChanged) if attempt < 3 => continue,
            other => return other,
        }
    }
    unreachable!()
}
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
pub(in crate::runtime) fn drag_modifiers(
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

/// Owned key releases from this press's keyboard epoch (for example, releasing
/// a key that was already held before the drag began) never terminate a drag.
pub(in crate::runtime) fn owned_key_ups(command: &InputCommand, held: u64) -> bool {
    use anyremote_session::KeyboardEvent::KeyEvent;
    let InputCommand::Keyboard { events, .. } = command else {
        return false;
    };
    !events.is_empty()
        && events
            .iter()
            .all(|e| matches!(e, KeyEvent { epoch, down: false, .. } if *epoch == held))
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
            // SAFETY: handle is a valid thread handle opened above and closed immediately below.
            let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
            // SAFETY: closes the thread handle opened by OpenThread above exactly once.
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
            // SAFETY: fg is properly initialized with cbSize for this synchronous query.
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
                .any(|h| {
                    // SAFETY: read-only thread query on a non-null HWND from GetGUIThreadInfo.
                    !h.0.is_null() && unsafe { GetWindowThreadProcessId(h, None) } == thread
                })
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
    coord_ref_delta: [i32; 2],
    coord_ref_remote: [i32; 2],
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

/// Returns true if another genuine visible, enabled, non-minimized, unowned
/// top-level window exists on `thread_id` (for example, a second browser window
/// that could accept a single-tab merge). Custom-titlebar single-window apps
/// (such as Qt/Electron/Skia windows) have no sibling merge target and can hand
/// off smoothly to local `WM_NCLBUTTONDOWN(HTCAPTION)` for OS snap & maximize.
fn has_same_thread_sibling_window(root: HWND, thread_id: u32) -> bool {
    use windows::Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                EnumThreadWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowRect,
                IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
            },
        },
    };
    if thread_id == 0 {
        return false;
    }
    struct Probe {
        root: HWND,
        found: bool,
    }
    unsafe extern "system" fn inspect(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        // SAFETY: lparam points to Probe live for the EnumThreadWindows call.
        let probe = unsafe { &mut *(lparam.0 as *mut Probe) };
        if hwnd == probe.root {
            return windows::core::BOOL(1);
        }
        // SAFETY: read-only visibility, style, cloaking, and bounds checks.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || !IsWindowEnabled(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
            {
                return windows::core::BOOL(1);
            }
            if GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.0.is_null()) {
                return windows::core::BOOL(1);
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOOLWINDOW.0) != 0 {
                return windows::core::BOOL(1);
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                return windows::core::BOOL(1);
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err()
                || rect.right <= rect.left
                || rect.bottom <= rect.top
            {
                return windows::core::BOOL(1);
            }
        }
        probe.found = true;
        windows::core::BOOL(0)
    }
    let mut probe = Probe { root, found: false };
    // SAFETY: EnumThreadWindows reads top-level HWNDs for `thread_id`.
    let _ = unsafe { EnumThreadWindows(thread_id, Some(inspect), LPARAM(&raw mut probe as isize)) };
    probe.found
}

impl Press {
    /// Called only while input still owns this press and the same root is
    /// translating in lockstep with the pointer. A child caption can belong to
    /// a tab or pane, so client-area origins only qualify when allowed (e.g.
    /// no same-thread sibling window exists to receive a tab merge).
    fn caption_feedback(
        &self,
        current: &WindowSnapshot,
        capture: HWND,
        allow_client_caption: bool,
    ) -> bool {
        let capture_belongs = capture == self.original.hwnd
            // SAFETY: value-only Win32 parent/child relationship query.
            || (!capture.0.is_null() && unsafe { IsChild(self.original.hwnd, capture).as_bool() });
        (self.caption_origin || allow_client_caption)
            && capture_belongs
            && resize::same_frame(&self.original, current)
            && (self.original.layout_matches(current)
                || resize::is_dpi_rounded_translation(self.original.window, current.window))
            && current.window != self.original.window
            && current.position_revision > self.original.position_revision
            && self.delivery.last_submitted_point().is_some_and(|point| {
                caption_translation_agrees(self.anchor, self.original.window, point, current.window)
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

    fn observed_source_translation(
        &self,
        view: &WindowView,
        current: &WindowSnapshot,
    ) -> Option<(Motion, HWND, bool)> {
        if let Some((motion, capture)) = self.observed_native(view, current) {
            return Some((motion, capture, true));
        }
        if matches!(self.motion, Motion::Resizing(_))
            || self.original.maximized
            || current.maximized
        {
            return None;
        }
        match thread_drag_owner_retry(&view.input, &self.original, current) {
            Ok(Some(ThreadDragOwner::SourceMove { native_loop }))
                if resize::same_frame(&self.original, current)
                    && (self.original.layout_matches(current)
                        || (current.position_revision != self.original.position_revision
                            && resize::is_dpi_rounded_translation(
                                self.original.window,
                                current.window,
                            )))
                    && current.window != self.original.window =>
            {
                Some((Motion::Translating, current.hwnd, native_loop))
            }
            _ => None,
        }
    }

    /// Single source of truth shared by `thread_drag_active()` and
    /// `try_thread_drag_input()`: decides whether an active `ThreadDragOwner`
    /// should run on the unified screen-space thread-drag lane instead of the
    /// resize/source-geometry lane. Border resizes stay undecided until the
    /// window translates with unchanged layout/frame.
    pub(super) fn handles_thread_drag(
        &self,
        owner: ThreadDragOwner,
        current: &WindowSnapshot,
    ) -> bool {
        if matches!(self.motion, Motion::Resizing(_)) {
            return false;
        }
        match owner {
            ThreadDragOwner::SiblingActive(_)
            | ThreadDragOwner::SourceMove { native_loop: false } => true,
            ThreadDragOwner::SourceMove { native_loop: true } => {
                !self.observe_resize
                    || self.original.maximized
                    || (current.window != self.original.window
                        && resize::same_frame(&self.original, current)
                        && (self.original.layout_matches(current)
                            || (current.position_revision != self.original.position_revision
                                && resize::is_dpi_rounded_translation(
                                    self.original.window,
                                    current.window,
                                ))))
            }
            ThreadDragOwner::SourcePending | ThreadDragOwner::SiblingPending(_) => false,
        }
    }

    /// True once a held drag on a maximized window transitions that same root
    /// out of maximized state directly into a same-thread window move. Returns
    /// `Some(true)` for a genuine `GUI_INMOVESIZE` caption drag (hand off to
    /// local native `HTCAPTION` for FancyZones / OS snap) or `Some(false)` for
    /// a client-control move (e.g. maximized 1-tab browser window drag, which
    /// stays in remote `SourceMove` without sending `WM_CANCELMODE`).
    fn maximized_source_move(&self, view: &WindowView, current: &WindowSnapshot) -> Option<bool> {
        if !self.follow_maximized_caption || !self.original.maximized || current.maximized {
            return None;
        }
        let keys = view.input.keyboard_state();
        if !keys.synchronized
            || keys.epoch != self.identity.epoch()
            || !view.input.owns_button(anyremote_input::Button::Left)
        {
            return None;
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
            return None;
        }
        match thread_drag_owner_retry(&view.input, &self.original, current) {
            Ok(Some(ThreadDragOwner::SourceMove { native_loop })) => {
                // Hand off to local WM_NCLBUTTONDOWN(HTCAPTION) when either:
                // - the press originated on a titlebar (HTCAPTION) inside GUI_INMOVESIZE, or
                // - no same-thread sibling window exists to receive a tab merge (e.g. custom
                //   Qt/Electron/Skia titlebars whose root/child returned HTCLIENT).
                // For HTCLIENT multi-window single-tab drags, stay in remote SourceMove so
                // dragging into a sibling window's tab strip still merges cleanly.
                Some(
                    (self.caption_origin && native_loop)
                        || !has_same_thread_sibling_window(current.hwnd, current.thread_id),
                )
            }
            _ => None,
        }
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
    pub(in crate::runtime) fn active_drag_original(&self) -> Option<&WindowSnapshot> {
        self.hit_tests
            .drag
            .active
            .as_ref()
            .map(|press| &press.original)
    }

    pub(in crate::runtime) fn active_drag_press_for_window(
        &self,
        connection: u64,
        attachment: u64,
        window_id: u64,
    ) -> Option<(RequestId, WindowSnapshot)> {
        let press = self.hit_tests.drag.active.as_ref()?;
        (press.identity.connection() == connection
            && press.identity.attachment() == attachment
            && press.original.id.value() == window_id)
            .then(|| (press.identity.down(), press.original.clone()))
    }

    pub(in crate::runtime) fn active_thread_drag(&self) -> bool {
        self.hit_tests
            .drag
            .active
            .as_ref()
            .is_some_and(|press| press.delivery.is_thread_drag())
    }

    /// Annotate a real directory observation for the controller which owns
    /// the press. Consuming a video mapping and updating placement are independent.
    pub(in crate::runtime) fn directory_translation(
        &mut self,
        connection: u64,
        window: &anyremote_session::WindowInfo,
    ) -> Option<anyremote_session::RootTranslation> {
        self.directory_translation_with(connection, window, None)
    }

    pub(in crate::runtime) fn directory_translation_with(
        &mut self,
        connection: u64,
        window: &anyremote_session::WindowInfo,
        sampled: Option<&WindowSnapshot>,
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
        let current = match sampled {
            Some(snapshot) => snapshot.clone(),
            None => live_snapshot_retry(&view.target).ok()?,
        };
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
            if let Some((motion, capture, native_loop)) =
                press.observed_source_translation(view, &current)
            {
                if motion != Motion::Translating {
                    return None;
                }
                let no_sibling = !has_same_thread_sibling_window(current.hwnd, current.thread_id);
                let moved_enough = (current.window.left - press.original.window.left)
                    .abs()
                    .max((current.window.top - press.original.window.top).abs())
                    >= 6;
                let allow_client_caption = no_sibling && (native_loop || moved_enough);
                (native_loop || allow_client_caption)
                    && press.caption_feedback(&current, capture, allow_client_caption)
                    && lbutton_down
            } else {
                let handoff_caption = press.maximized_source_move(view, &current)?;
                handoff_caption && lbutton_down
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
        let Ok(current) = live_snapshot_retry(&view.target) else {
            return;
        };
        if let Some((motion, capture, _)) = press.observed_source_translation(view, &current) {
            self.hit_tests.drag.released =
                press.released(req.id, current, motion, capture, Instant::now());
        } else if press.delivery.is_thread_drag()
            && !press.original.maximized
            && resize::same_frame(&press.original, &current)
            && (press.original.layout_matches(&current)
                || (current.position_revision != press.original.position_revision
                    && resize::is_dpi_rounded_translation(press.original.window, current.window)))
            && current.window != press.original.window
        {
            self.hit_tests.drag.released = press.released(
                req.id,
                current.clone(),
                Motion::Translating,
                current.hwnd,
                Instant::now(),
            );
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
                    || drag_modifiers(&req.command, press.identity.epoch()).is_some()
                    || owned_key_ups(&req.command, press.identity.epoch());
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
            coord_ref_delta: [0, 0],
            coord_ref_remote: anchor,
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
            if let Some((motion, _, _)) = press.observed_source_translation(view, &current) {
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

    /// Resolves exact host screen coordinates for a stationary mapped window
    /// currently underneath the client pointer during a cross-window drag,
    /// skipping any window that is itself translating.
    fn resolve_stationary_drag_landing(
        &self,
        connection: u64,
        over: anyremote_session::MappedPointerPoint,
        translating_hwnd: Option<HWND>,
    ) -> Option<(HWND, ScreenPoint)> {
        let (target_hwnd, stream) = if let Some(parked) = self
            .parallel
            .parked
            .get(&over.attachment)
            .filter(|view| view.identity.connection_id == connection)
        {
            (parked.target.hwnd(), &parked.stream)
        } else {
            let active = self.active.as_ref().filter(|a| {
                a.identity.id == over.attachment && a.identity.connection_id == connection
            })?;
            let view = active.view.window().ok()?;
            (view.target.hwnd(), &view.stream)
        };
        if translating_hwnd == Some(target_hwnd) {
            return None;
        }
        let (snap, local) = stream.pointer(over.mapping_id, over.point).ok()?;
        let x = snap.client.left.checked_add(local.x)?;
        let y = snap.client.top.checked_add(local.y)?;
        Some((target_hwnd, ScreenPoint { x, y }))
    }

    /// Returns the parked sibling attachment currently carrying an active
    /// same-thread drag (`ThreadDragOwner::SiblingActive`), if any, so video
    /// capture and flush can temporarily boost that target window to 60 FPS.
    pub(in crate::runtime) fn drag_video_carrier_attachment(&self) -> Option<u64> {
        let press = self.hit_tests.drag.active.as_ref()?;
        let owner = if let Some(retained) = self.retained_drag.as_ref().filter(|r| {
            r.connection_id == press.identity.connection()
                && r.origin_attachment == press.identity.attachment()
        }) {
            thread_drag_owner_retry(&retained.input, &press.original, &press.original)
                .ok()
                .flatten()
        } else if let Some(view) = self
            .active
            .as_ref()
            .filter(|a| {
                a.identity.connection_id == press.identity.connection()
                    && a.identity.id == press.identity.attachment()
            })
            .and_then(|a| a.view.window().ok())
        {
            let live = live_snapshot_retry(&view.target).ok();
            let probe = live.as_ref().unwrap_or(&view.previous);
            thread_drag_owner_retry(&view.input, &press.original, probe)
                .ok()
                .flatten()
        } else {
            None
        };
        let Some(ThreadDragOwner::SiblingActive(hwnd)) = owner else {
            return None;
        };
        self.parallel
            .parked
            .iter()
            .find(|(_, view)| view.target.hwnd() == hwnd)
            .map(|(&id, _)| id)
    }

    /// Synchronizes dynamic 60 FPS video boost for whichever parked sibling
    /// currently holds `ThreadDragOwner::SiblingActive` during a drag, and
    /// restores parked cadence once the drag moves elsewhere or finishes.
    pub(in crate::runtime) fn sync_drag_video_focus(&mut self, hint: Option<ThreadDragOwner>) {
        let carrier = match hint {
            Some(ThreadDragOwner::SiblingActive(hwnd)) => self
                .parallel
                .parked
                .iter()
                .find(|(_, view)| view.target.hwnd() == hwnd)
                .map(|(&id, _)| id),
            Some(_) => None,
            None => self.drag_video_carrier_attachment(),
        };
        if carrier == self.drag_boosted_attachment {
            return;
        }
        if let Some(old) = self.drag_boosted_attachment.take() {
            let restored = self.parked_video_tier(old);
            if let Some(view) = self.parallel.parked.get_mut(&old) {
                let _ = view.stream.set_active_mode(false, restored);
            }
        }
        if let Some(new_id) = carrier
            && let Some(view) = self.parallel.parked.get_mut(&new_id)
        {
            let _ = view
                .stream
                .set_active_mode(false, crate::media_ipc::VideoTier::Active);
            view.stream.refresh_frame();
            self.drag_boosted_attachment = Some(new_id);
        }
    }

    /// Unified screen-space same-thread window-drag router for both
    /// `layout_control_input` and `anchored_drag_motion`. Handles primary-root
    /// moves (`GUI_INMOVESIZE` and app-driven `SetWindowPos + SetCapture`,
    /// normal or maximized-to-normal) and same-thread sibling drags (tab
    /// tear-out / cross-window merge, including `RetainedDrag` after the
    /// single-tab origin closes) through one path with piecewise-continuous
    /// cross-window coordinates and zero prewrite `StateChanged` leaks.
    pub(super) fn try_thread_drag_input(
        &mut self,
        connection: u64,
        req: &InputRequest,
        current: &WindowSnapshot,
    ) -> Result<Option<bool>> {
        let (original, resizing, epoch, anchor, down, has_workspace, handles_native_loop) = {
            let press = self
                .hit_tests
                .drag
                .active
                .as_ref()
                .context("thread drag press ended")?;
            (
                press.original.clone(),
                matches!(press.motion, Motion::Resizing(_)),
                press.identity.epoch(),
                press.anchor,
                press.identity.point(),
                press
                    .layout
                    .as_ref()
                    .and_then(|l| l.workspace.as_ref())
                    .is_some(),
                press.handles_thread_drag(
                    ThreadDragOwner::SourceMove { native_loop: true },
                    current,
                ),
            )
        };
        if resizing {
            return Ok(None);
        }
        let now = Instant::now();
        let moving = matches!(req.command, InputCommand::PointerMove { .. });
        let is_retained = self.retained_drag.as_ref().is_some_and(|r| {
            r.connection_id == connection && r.origin_attachment == req.attachment
        });
        let was_thread_drag = self
            .hit_tests
            .drag
            .active
            .as_ref()
            .is_some_and(|p| p.delivery.is_thread_drag());
        let owner = {
            let (target, input, pending_slot) = if is_retained {
                let retained = self.retained_drag.as_mut().expect("retained drag checked");
                (
                    &retained.target,
                    &mut retained.input,
                    &mut retained.pending_thread_drag,
                )
            } else {
                let view = self
                    .active
                    .as_mut()
                    .context("view ended")?
                    .view
                    .window_mut()?;
                (&view.target, &mut view.input, &mut view.pending_thread_drag)
            };
            let owner = deferred::prewrite_read(|| input.thread_drag_owner(&original, current))?;
            match owner {
                Some(ThreadDragOwner::SourceMove { native_loop: true })
                    if !is_retained && !handles_native_loop =>
                {
                    return Ok(None);
                }
                Some(ThreadDragOwner::SourceMove { native_loop }) if !is_retained => {
                    *pending_slot = None;
                    Some(ThreadDragOwner::SourceMove { native_loop })
                }
                Some(ThreadDragOwner::SiblingActive(hwnd)) => {
                    *pending_slot = None;
                    Some(ThreadDragOwner::SiblingActive(hwnd))
                }
                Some(ThreadDragOwner::SiblingPending(_)) => {
                    if crate::attachment::retain_pending_thread_drag_slot(pending_slot, now) {
                        return Err(deferred::awaiting_observation());
                    }
                    None
                }
                Some(ThreadDragOwner::SourcePending) if !is_retained => {
                    if moving {
                        if crate::attachment::retain_pending_thread_drag_slot(pending_slot, now) {
                            return Err(deferred::awaiting_observation());
                        }
                        None
                    } else {
                        *pending_slot = None;
                        Some(ThreadDragOwner::SourcePending)
                    }
                }
                _ => {
                    // SAFETY: read-only foreground query on the current input desktop.
                    let fg = unsafe { GetForegroundWindow() };
                    if fg.0.is_null()
                        && pending_slot.is_some_and(|pending| now < pending.deadline)
                    {
                        return Err(deferred::awaiting_observation());
                    }
                    if was_thread_drag
                        && (fg.0.is_null()
                            || (fg != target.hwnd()
                                && target.owns_cleanup_thread_window(fg).unwrap_or(false)))
                        && crate::attachment::retain_pending_thread_drag_slot(pending_slot, now)
                    {
                        return Err(deferred::awaiting_observation());
                    }
                    None
                }
            }
        };
        let Some(owner) = owner else {
            return Ok(None);
        };

        if moving {
            let InputCommand::PointerMove { point: signed, .. } = req.command else {
                unreachable!()
            };
            let delta = [
                i32::try_from(i64::from(signed[0]) - i64::from(down[0]))?,
                i32::try_from(i64::from(signed[1]) - i64::from(down[1]))?,
            ];
            let translating_hwnd = owner.is_source_move().then_some(current.hwnd);
            let landed = req.gesture.and_then(|s| s.over).and_then(|over| {
                self.resolve_stationary_drag_landing(connection, over, translating_hwnd)
            });
            if let Some((dest_hwnd, dest_screen)) = landed
                && owner.is_source_move()
            {
                let _dpi = native::PhysicalPixels::new();
                // SAFETY: read-only hit query; if an unrelated host window
                // sits between the moving source and the stationary merge
                // target on the host desktop, place the target directly below
                // the moving source without activating it.
                unsafe {
                    let hit_root = GetAncestor(
                        WindowFromPoint(POINT {
                            x: dest_screen.x,
                            y: dest_screen.y,
                        }),
                        GA_ROOT,
                    );
                    if hit_root != current.hwnd && hit_root != dest_hwnd {
                        let _ = SetWindowPos(
                            dest_hwnd,
                            Some(current.hwnd),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                        );
                    }
                }
            }

            let State {
                active: active_press,
                shield,
                ..
            } = &mut self.hit_tests.drag;
            shield.hide();
            let press = active_press.as_mut().context("thread drag press ended")?;
            let requested = if let Some((_, dest_screen)) = landed {
                press.coord_ref_delta = delta;
                press.coord_ref_remote = [dest_screen.x, dest_screen.y];
                dest_screen
            } else {
                ScreenPoint {
                    x: i32::try_from(
                        i64::from(press.coord_ref_remote[0])
                            + i64::from(delta[0])
                            - i64::from(press.coord_ref_delta[0]),
                    )?,
                    y: i32::try_from(
                        i64::from(press.coord_ref_remote[1])
                            + i64::from(delta[1])
                            - i64::from(press.coord_ref_delta[1]),
                    )?,
                }
            };
            let destination = match press.layout.as_ref().and_then(|l| l.workspace.as_ref()) {
                Some(workspace) if has_workspace => workspace
                    .reachable_point(requested)
                    .map_err(|err| deferred::prewrite_error(err.into()))?,
                _ => requested,
            };
            let delivered = if is_retained {
                let retained = self.retained_drag.as_mut().expect("retained drag checked");
                match retained
                    .input
                    .try_move_thread_drag(epoch, &original, current, destination)
                {
                    Ok(Some(delivered)) => delivered,
                    Ok(None) => return Err(deferred::awaiting_observation()),
                    Err(error) => {
                        press.delivery.clear();
                        return Err(error.into());
                    }
                }
            } else {
                let view = self
                    .active
                    .as_mut()
                    .context("view ended")?
                    .view
                    .window_mut()?;
                if owner.is_source_move() {
                    let _ = view.stream.set_allow_translation(true);
                }
                match view
                    .input
                    .try_move_thread_drag(epoch, &original, current, destination)
                {
                    Ok(Some(delivered)) => delivered,
                    Ok(None) => return Err(deferred::awaiting_observation()),
                    Err(error) => {
                        press.delivery.clear();
                        return Err(error.into());
                    }
                }
            };
            if !is_retained
                && owner.is_source_move()
                && !original.maximized
                && current.window != original.window
            {
                press.motion = Motion::Translating;
            }
            press.delivery.record_thread_drag(delivered);
            self.sync_drag_video_focus(Some(owner));
            self.publish_live_drag_positions(owner);
            return Ok(Some(true));
        }

        let expected = {
            let State {
                active: active_press,
                shield,
                ..
            } = &mut self.hit_tests.drag;
            shield.hide();
            let press = active_press.as_mut().context("thread drag press ended")?;
            press
                .delivery
                .last_submitted_point()
                .unwrap_or(ScreenPoint {
                    x: anchor[0],
                    y: anchor[1],
                })
        };
        if is_retained {
            let retained = self.retained_drag.as_mut().expect("retained drag checked");
            if !retained
                .input
                .try_release_thread_drag(epoch, &original, current, expected)?
            {
                return Err(deferred::awaiting_observation());
            }
        } else {
            let view = self
                .active
                .as_mut()
                .context("view ended")?
                .view
                .window_mut()?;
            if !view
                .input
                .try_release_thread_drag(epoch, &original, current, expected)?
            {
                return Err(deferred::awaiting_observation());
            }
            view.drag_visual_press = None;
            let _ = view.stream.set_allow_translation(false);
            if owner.is_source_move()
                && let Ok(settled) = live_snapshot_retry(&view.target)
                && let Some(released) = self.hit_tests.drag.released.as_mut()
                && released.measured.id == settled.id
                && !settled.maximized
            {
                released.measured = settled;
            }
        }
        self.sync_drag_video_focus(None);
        crate::diagnostic!(
            "{}",
            serde_json::json!({
                "event": "thread_drag_release",
                "request_id": req.id,
                "source": req.attachment,
                "retained": is_retained,
                "owner": if owner.is_sibling() { "sibling" } else { "source" },
                "landed": [expected.x, expected.y],
            })
        );
        Ok(Some(true))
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
        let (q, original_id, original_snapshot) = {
            let press = self
                .hit_tests
                .drag
                .active
                .as_ref()
                .context("root drag has expired")?;
            let q = press.identity.query();
            ensure!(
                q.connection == connection
                    && q.attachment == req.attachment
                    && Some(q.request) == req.observe_root_drag
                    && press.identity.epoch() == *epoch
                    && *mapping_id >= q.mapping,
                "stale root press"
            );
            (q, press.original.id, press.original.clone())
        };
        let is_retained = self.retained_drag.as_ref().is_some_and(|r| {
            r.connection_id == connection && r.origin_attachment == req.attachment
        });
        let current = if is_retained {
            let retained = self.retained_drag.as_ref().expect("retained drag checked");
            ensure!(
                retained.target.id() == original_id
                    && retained.input.owns_button(anyremote_input::Button::Left),
                "retained drag no longer owns the press"
            );
            original_snapshot
        } else {
            let active = self.active.as_ref().context("inactive source drag")?;
            let view = active.view.window()?;
            ensure!(
                view.target.id() == original_id
                    && view.input.owns_button(anyremote_input::Button::Left),
                "source no longer owns the press"
            );
            match deferred::prewrite_read(|| view.target.snapshot()) {
                Ok(snapshot) => snapshot,
                Err(error)
                    if matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(
                            anyremote_windows_control::Error::Closed
                                | anyremote_windows_control::Error::StaleTarget
                        )
                    ) =>
                {
                    original_snapshot
                }
                Err(error) => return Err(error),
            }
        };
        if self
            .try_thread_drag_input(connection, req, &current)?
            .is_some()
        {
            return Ok(());
        }
        ensure!(!is_retained, "retained drag lost same-thread sibling owner");
        let press = self
            .hit_tests
            .drag
            .active
            .as_mut()
            .context("root drag has expired")?;
        let original = &press.original;
        let active = self.active.as_mut().context("inactive source drag")?;
        let view = active.view.window_mut()?;
        if press.maximized_source_move(view, &current).is_some() {
            return Ok(());
        }
        ensure!(
            current.foreground
                && current.visible
                && current.enabled
                && !current.minimized
                && current.maximized == original.maximized,
            "source drag target changed"
        );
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
