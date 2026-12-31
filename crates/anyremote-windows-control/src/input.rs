//! One serial desktop input owner, using the transport-independent receiver.
use crate::{
    Error, TrackedDisplay, TrackedWindow, WindowId, WindowSnapshot, WindowTracker, desktop::Desktop,
};
use anyremote_input::{
    Button, ButtonBackend, Buttons, KeyIdentity, KeyboardBackend, KeyboardEvent, KeyboardReceiver,
    KeyboardState, ReceiveError, ReceiveFailure,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    error, fmt,
    marker::PhantomData,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::{
        Accessibility::NotifyWinEvent, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*,
    },
};

mod cancel_mode;
mod capture;
mod desktop_input;
mod gesture;
#[cfg(test)]
mod held_move_tests;
mod pointer;
mod root_motion;
mod source_capture;
mod workspace_drag;
pub use pointer::{
    ALLOWED_PEN_FLAGS, MAX_TOUCH_CONTACTS, PointerContactInput, PointerContactPhase,
    SyntheticPointerDevice,
};
pub use workspace_drag::{DragWorkspace, WorkspaceDragInput};
pub(crate) mod system_drag;
use capture::PointerOrigin;
pub use desktop_input::DesktopInputController;
use gesture::DesktopGesture;
pub use system_drag::DragVisual;

/// Position in physical pixels, relative to the target window's native client origin.
///
/// Negative offsets (or offsets past the native client right/bottom edge) are
/// valid when addressing nonclient pixels inside the authorized window's bounds
/// (such as classic Win32 `HMENU` menu bars, `WS_VSCROLL`/`WS_HSCROLL`
/// scrollbars, or dialog captions) or during owned capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientPoint {
    /// Horizontal offset from native `client.left` in physical pixels.
    pub x: i32,
    /// Vertical offset from native `client.top` in physical pixels.
    pub y: i32,
}

/// Position in physical screen pixels, including negative monitor origins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenPoint {
    /// Horizontal physical screen coordinate.
    pub x: i32,
    /// Vertical physical screen coordinate.
    pub y: i32,
}

struct PreparedMotion {
    input: MOUSEINPUT,
    destination: MotionDestination,
    window: WindowId,
}

struct MotionDestination {
    point: POINT,
    translation_revision: Option<u64>,
    system_receiver: bool,
    source_motion: Option<system_drag::CapturedMotion>,
}

#[derive(Clone, Copy)]
struct TranslationHistory {
    first: u64,
    latest: u64,
}

impl TranslationHistory {
    fn submitted(previous: Option<Self>, revision: u64) -> Self {
        Self {
            first: previous.map_or(revision, |p| p.first),
            latest: revision,
        }
    }

    fn check_from(self, frame: u64, live: u64) -> Result<u64, Error> {
        if self.first <= frame && frame < live && self.latest <= live {
            Ok(frame.min(self.latest))
        } else {
            Err(Error::StaleGeometry)
        }
    }
}

#[derive(Clone, Copy)]
struct CapturedFrame<'a> {
    presented: &'a WindowSnapshot,
    motion: Option<WindowMotion>,
}

/// The placement accepted when this controller actually submitted the DOWN.
#[derive(Clone, Copy)]
struct PressPlacement {
    input: u64,
    position: u64,
    layout: u64,
}

impl PressPlacement {
    fn new(snapshot: &WindowSnapshot) -> Self {
        Self {
            input: snapshot.input_revision,
            position: snapshot.position_revision,
            layout: snapshot.layout_revision,
        }
    }

    fn includes(self, frame: Self) -> bool {
        frame.input >= self.input && frame.position == self.position && frame.layout == self.layout
    }
}

#[derive(Clone, Copy)]
struct WindowMotion {
    down: Option<PressPlacement>,
    translation: Option<TranslationHistory>,
}

impl WindowMotion {
    fn new(geometry: &WindowSnapshot) -> Self {
        Self {
            down: Some(PressPlacement::new(geometry)),
            translation: None,
        }
    }

    fn submitted(&mut self, revision: Option<u64>) {
        if self.translation.is_some() && revision.is_none() {
            // MOVEs routed away from the captured translation cannot rebind its origin.
            self.down = None;
        }
        self.translation =
            revision.map(|stamp| TranslationHistory::submitted(self.translation, stamp));
    }

    fn check_return(self, frame: PressPlacement, live: u64) -> Result<u64, Error> {
        let history = self.translation.ok_or(Error::StaleGeometry)?;
        // A static window can keep presenting the original placement. That
        // frame identifies the DOWN coordinate system. The first successful
        // captured MOVE starts the independently checked native event history.
        let from = if self.down.is_some_and(|down| down.includes(frame)) {
            frame.input.max(history.first)
        } else {
            frame.input
        };
        history.check_from(from, live)
    }
}

impl CapturedFrame<'_> {
    fn check_from(self, current: &WindowSnapshot) -> Result<u64, Error> {
        let returned = self.presented.position_revision != current.position_revision;
        if !self
            .presented
            .same_captured_placement(current, self.motion.is_some())
        {
            return Err(Error::StaleGeometry);
        }
        if !returned {
            return Ok(self.presented.input_revision);
        }
        self.motion
            .ok_or(Error::StaleGeometry)?
            .check_return(PressPlacement::new(self.presented), current.input_revision)
    }
}

/// Coordinate policy for a held movement after validating its native receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HeldPointerBounds {
    /// Submit the original point. Positions outside the window require owned capture.
    Exact,
    /// Clamp ordinary movement to the native client rectangle. System drag/drop
    /// uses the original point and requires it to be inside the authorized client.
    OrdinaryClient,
    /// Clamp ordinary movement to the authorized window rectangle (preserving
    /// nonclient controls such as classic scrollbars and menu bars). System
    /// drag/drop still uses the original point inside the native client.
    OrdinaryWindow,
}

#[derive(Clone, Copy)]
enum MotionBounds<'a> {
    Held(HeldPointerBounds),
    NativeMoveSize {
        move_grip: Option<ClientPoint>,
        location_frame: Option<CapturedFrame<'a>>,
    },
}

/// Result of one attempt to move the pointer during an owned left-button press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum HeldPointerMove {
    /// Windows accepted the native movement.
    Applied,
    /// No movement was submitted. The geometry or capture handoff needs a fresh observation.
    AwaitingObservation,
}

/// Outcome of a signed movement during a press mapped to one source window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum SourcePointerMove {
    /// Windows accepted a movement to this physical pixel.
    Submitted(ScreenPoint),
    /// No input was submitted. Retry on a fresh observation within the current deadline.
    AwaitingObservation,
    /// The user's pointer left the source during a witnessed system data drag.
    /// The native pointer stayed put. An in-source movement must actually be
    /// submitted before the receiver can accept an owned release again.
    OutsideSource,
}

impl HeldPointerMove {
    fn from_submission(point: Option<ScreenPoint>) -> Self {
        if point.is_some() {
            Self::Applied
        } else {
            Self::AwaitingObservation
        }
    }
}

/// Independent cleanup results. Keyboard cleanup always proceeds. Mouse UPs
/// wait if cancellation of the original native capture could not be confirmed.
#[derive(Debug)]
pub struct CleanupError {
    /// First unsuccessful keyboard release, if any.
    pub keyboard: Option<ReceiveFailure<Error>>,
    /// First unsuccessful mouse-button release, if any.
    pub pointer: Option<Error>,
}
impl fmt::Display for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "input cleanup incomplete")?;
        if let Some(error) = &self.keyboard {
            write!(f, "; keyboard: {error}")?;
        }
        if let Some(error) = &self.pointer {
            write!(f, "; pointer: {error}")?;
        }
        Ok(())
    }
}
impl error::Error for CleanupError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        self.keyboard
            .as_ref()
            .map(|e| e as &dyn error::Error)
            .or_else(|| self.pointer.as_ref().map(|e| e as &dyn error::Error))
    }
}

/// Original reason a coordinated input operation failed.
#[derive(Debug)]
pub enum ControlFailure {
    /// A keyboard batch failed validation or native insertion.
    Keyboard(ReceiveError<Error>),
    /// A native target, pointer or desktop check failed.
    Native(Error),
}
impl fmt::Display for ControlFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keyboard(e) => e.fmt(f),
            Self::Native(e) => e.fmt(f),
        }
    }
}
impl error::Error for ControlFailure {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(match self {
            Self::Keyboard(e) => e,
            Self::Native(e) => e,
        })
    }
}

/// A rejected operation and any failed cross-device cleanup.
#[derive(Debug)]
pub struct ControlError {
    /// The operation's original failure.
    pub cause: ControlFailure,
    /// Releases still pending after the operation failed.
    pub cleanup: Option<Box<CleanupError>>,
}
impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)?;
        if let Some(error) = &self.cleanup {
            write!(f, "; {error}")?;
        }
        Ok(())
    }
}
impl error::Error for ControlError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Default)]
struct Gate {
    active: bool,
    is_desktop: bool,
    keys: Vec<KeyIdentity>,
    buttons: Vec<Button>,
    pointer_targets: Vec<PointerTarget>,
    scope: Vec<TrackedWindow>,
    gesture: DesktopGesture,
    retiring_drag: Option<system_drag::RetiringDrag>,
}
impl Gate {
    fn clean(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }
}
fn gates() -> &'static Mutex<HashMap<Desktop, Gate>> {
    static GATES: OnceLock<Mutex<HashMap<Desktop, Gate>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

// Reserve the desktop during recovery, without holding a lock while sending a
// cancellation message to another window. Preserve pending UPs even on unwind.
struct Recovery {
    desktop: Desktop,
    gate: Gate,
}
impl Drop for Recovery {
    fn drop(&mut self) {
        let mut registry = gates().lock().unwrap_or_else(|p| p.into_inner());
        self.gate.active = false;
        if self.gate.clean() {
            registry.remove(&self.desktop);
        } else {
            registry.insert(self.desktop.clone(), std::mem::take(&mut self.gate));
        }
    }
}

#[derive(Clone)]
enum PointerTarget {
    // Only successful MOVEs in this DOWN's native translation carry history.
    Window(TrackedWindow, WindowMotion),
    Desktop(PointerOrigin),
}

/// Thread-bound control of explicitly authorized windows on WinSta0/Default.
///
/// A process may have only one live controller per desktop. Reset/acknowledgment
/// establishes a keyboard epoch also used by pointer operations. Input errors
/// invalidate that epoch and attempt all owned releases; stale packets leave
/// newer ownership alone. Call [`Self::release_all`] on focus loss, disconnect,
/// target changes and cancellation, then exchange a newer reset before reuse.
///
/// This has no hidden input thread or timer. The caller must watch window and
/// connection events and perform cleanup promptly on this controller's thread.
/// `SendInput` targets the global input stream: eligibility checks cannot make
/// foreground changes atomic, or distinguish a concurrent physical same-key
/// press. This is cooperative input ownership, not a security boundary.
///
/// Drop tries cleanup. Failed releases remain in a process-local quarantine;
/// [`Self::recover_pending`] must succeed before another controller can start.
/// Explicit cleanup is required to observe errors. Process termination cannot
/// preserve quarantine or guarantee key releases.
pub struct InputController {
    keyboard: KeyboardReceiver<NativeKeyboard>,
    buttons: Buttons,
    synthetic_pointers: pointer::SyntheticPointers,
    // Provenance only. Buttons remains the sole accepted-DOWN state.
    pointer_targets: Vec<(Button, PointerTarget)>,
    captured_control: Option<source_capture::Position>,
    gesture: RefCell<DesktopGesture>,
    system_drag: RefCell<Option<system_drag::Drag>>,
    retiring_drag: Option<system_drag::RetiringDrag>,
    observe_drag_visuals: bool,
    // Some providers emit their native drag lifecycle only while a UIA
    // client is listening. This subscription has no input authority.
    _drag_interest: Option<system_drag::interest::Lease>,
    scope: Rc<RefCell<Vec<TrackedWindow>>>,
    desktop: Desktop,
    // SendInput and the desktop eligibility checks must run on the same UI thread.
    _thread: PhantomData<Rc<()>>,
}

fn ensure_no_physical_buttons_held() -> Result<(), Error> {
    for button in Button::ALL {
        // SAFETY: Fixed physical button VK query; refuses hover during any active click/drag.
        if unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0 {
            return Err(Error::ForeignInput(button.virtual_key()));
        }
    }
    Ok(())
}

fn can_unmask_hover_occluder(target: HWND, hit: HWND) -> bool {
    if hit.0.is_null() {
        return false;
    }
    // SAFETY: read-only Win32 Z-order, menu-mode, style, and class queries.
    unsafe {
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut gui).is_ok() && gui.flags.contains(GUI_INMENUMODE) {
            return false;
        }
        let hit_root = {
            let root = GetAncestor(hit, GA_ROOT);
            if root.0.is_null() { hit } else { root }
        };
        if hit_root == target {
            return false;
        }
        let ex_style = GetWindowLongPtrW(hit_root, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOPMOST.0) != 0 {
            return false;
        }
        if GetWindow(hit_root, GW_OWNER).ok() == Some(target) {
            return false;
        }
        let mut class_buf = [0u16; 32];
        let len = GetClassNameW(hit_root, &mut class_buf);
        if len > 0 && String::from_utf16_lossy(&class_buf[..len as usize]) == "#32768" {
            return false;
        }
        true
    }
}

fn validate_hover_window(
    target: &TrackedWindow,
    geometry: &WindowSnapshot,
    point: ClientPoint,
) -> Result<POINT, Error> {
    Desktop::current()?.ensure_active()?;
    ensure_no_physical_buttons_held()?;
    let current = target.snapshot_settled()?;
    if !current.visible || !current.enabled || current.minimized {
        return Err(Error::StateChanged);
    }
    // Check geometric/layout identity without rejecting on non-geometric WinEvents
    // such as window title or tooltip/state changes that advance input_revision.
    if geometry.id != current.id
        || geometry.position_revision != current.position_revision
        || !geometry.layout_matches(&current)
        || geometry.client != current.client
    {
        return Err(Error::StaleGeometry);
    }
    let screen = screen_point(&current, point)?;
    if !current.window.contains(screen.x, screen.y) {
        return Err(Error::OutsideTarget);
    }
    let _dpi = DpiScope::new()?;
    // SAFETY: Read-only hit test of a physical screen coordinate; sends no messages.
    let hit = unsafe { WindowFromPoint(screen) };
    if !belongs(current.hwnd, hit) {
        // On a shared single-monitor virtual desktop, multiple full-size mapped
        // windows stack at the same coordinates even when arranged side-by-side
        // on the client. Raise the hovered mapped window without activating it
        // (preserving foreground and keyboard focus) when occluded only by an
        // ordinary non-topmost window, then re-verify live hit ownership.
        if can_unmask_hover_occluder(current.hwnd, hit) {
            // SAFETY: Z-order-only non-activating raise on an authorized tracked HWND.
            let _ = unsafe {
                SetWindowPos(
                    current.hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            };
            // SAFETY: Read-only hit test verification after non-activating raise.
            let hit_after = unsafe { WindowFromPoint(screen) };
            if belongs(current.hwnd, hit_after) {
                // Pure Z-order `SetWindowPos(..., SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)`
                // only emits `EVENT_OBJECT_REORDER`, which Chromium's
                // `NativeWindowOcclusionTrackerWin` does not hook. Emit a non-blocking
                // `EVENT_SYSTEM_MOVESIZEEND` for the newly unmasked window so occluded
                // browser windows immediately recalculate occlusion and unhide their
                // `Chrome_RenderWidgetHostHWND` without stealing foreground focus.
                // SAFETY: Asynchronous, non-blocking WinEvent notification for a live HWND.
                unsafe {
                    NotifyWinEvent(
                        EVENT_SYSTEM_MOVESIZEEND,
                        current.hwnd,
                        OBJID_WINDOW.0,
                        CHILDID_SELF as i32,
                    );
                }
                return Ok(screen);
            }
        }
        return Err(Error::OutsideTarget);
    }
    Ok(screen)
}

fn validate_hover_desktop(
    display: &TrackedDisplay,
    geometry: &crate::DisplaySnapshot,
    point: ScreenPoint,
) -> Result<POINT, Error> {
    let desktop = Desktop::current()?;
    desktop.ensure_active()?;
    if display.desktop() != &desktop {
        return Err(Error::WrongDesktop);
    }
    ensure_no_physical_buttons_held()?;
    let current = display.snapshot()?;
    if current.id != geometry.id
        || current.revision != geometry.revision
        || current.bounds != geometry.bounds
    {
        return Err(Error::StaleGeometry);
    }
    if !current.bounds.contains(point.x, point.y) {
        return Err(Error::OutsideTarget);
    }
    Ok(POINT {
        x: point.x,
        y: point.y,
    })
}

/// Moves the shared system pointer over an unfocused, unobstructed window target
/// without claiming keyboard/button ownership or changing foreground focus.
///
/// Rejects if any physical mouse button is pressed, if the live window geometry
/// no longer matches `geometry`, or if another window occludes the target pixel.
pub fn hover_pointer(
    target: &TrackedWindow,
    geometry: &WindowSnapshot,
    point: ClientPoint,
) -> Result<(), Error> {
    let screen = validate_hover_window(target, geometry, point)?;
    inject_mouse(absolute_motion(screen)?)
}

/// Sends a mouse wheel scroll over an unfocused, unobstructed window target
/// without claiming keyboard/button ownership or changing foreground focus.
pub fn hover_wheel(
    target: &TrackedWindow,
    geometry: &WindowSnapshot,
    point: ClientPoint,
    delta: i16,
    horizontal: bool,
) -> Result<(), Error> {
    if delta == 0 {
        return Ok(());
    }
    let screen = validate_hover_window(target, geometry, point)?;
    let motion = absolute_motion(screen)?;
    inject_mouse(MOUSEINPUT {
        mouseData: i32::from(delta) as u32,
        dwFlags: motion.dwFlags
            | if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
        ..motion
    })
}

/// Moves the shared system pointer over an authorized display without claiming
/// keyboard/button ownership or changing foreground focus.
pub fn hover_desktop_pointer(
    display: &TrackedDisplay,
    geometry: &crate::DisplaySnapshot,
    point: ScreenPoint,
) -> Result<(), Error> {
    let screen = validate_hover_desktop(display, geometry, point)?;
    inject_mouse(absolute_motion(screen)?)
}

/// Sends a mouse wheel scroll over an authorized display without claiming
/// keyboard/button ownership or changing foreground focus.
pub fn hover_desktop_wheel(
    display: &TrackedDisplay,
    geometry: &crate::DisplaySnapshot,
    point: ScreenPoint,
    delta: i16,
    horizontal: bool,
) -> Result<(), Error> {
    if delta == 0 {
        return Ok(());
    }
    let screen = validate_hover_desktop(display, geometry, point)?;
    let motion = absolute_motion(screen)?;
    inject_mouse(MOUSEINPUT {
        mouseData: i32::from(delta) as u32,
        dwFlags: motion.dwFlags
            | if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
        ..motion
    })
}

/// Live same-thread ownership of an active held left-button window drag started
/// on the controller's primary window (same UI thread, no menu mode, and no
/// out-of-process system drag handoff).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadDragOwner {
    /// The primary window itself is being moved (translated) by its own UI
    /// thread - either inside Windows' native `WM_SYSCOMMAND` move loop
    /// (`native_loop == true`) or via application-driven `SetWindowPos` while
    /// the primary window or one of its children holds live mouse capture
    /// (`native_loop == false`, e.g. dragging a single-tab window by its tab).
    /// Also covers a maximized primary window that just un-maximized into
    /// either form of translation.
    SourceMove {
        /// True when the primary window owns `GUI_INMOVESIZE` with
        /// `hwndMoveSize == root` and `hwndCapture == root`.
        native_loop: bool,
    },
    /// The primary window already translated or un-maximized during this held
    /// press and is momentarily between capture/move-loop transitions (no
    /// foreign capture). Callers bound this transition with a short grace window.
    SourcePending,
    /// A same-thread visible foreground top-level sibling window outside the
    /// primary window's owned popup family actively owns `GUI_INMOVESIZE` or
    /// live mouse capture on the primary window's UI thread.
    SiblingActive(HWND),
    /// The primary window's UI thread foregrounded a visible top-level sibling
    /// outside the primary window's owned family before that sibling settled
    /// into `GUI_INMOVESIZE` or mouse capture.
    SiblingPending(HWND),
}

impl ThreadDragOwner {
    /// Whether input can be injected immediately in screen coordinates.
    pub fn is_active(self) -> bool {
        matches!(self, Self::SourceMove { .. } | Self::SiblingActive(_))
    }

    /// Whether the gesture is currently translating the primary window itself.
    pub fn is_source_move(self) -> bool {
        matches!(self, Self::SourceMove { .. })
    }

    /// Whether the gesture currently belongs to the primary window (active or pending).
    pub fn is_source(self) -> bool {
        matches!(self, Self::SourceMove { .. } | Self::SourcePending)
    }

    /// Whether the gesture currently belongs to a same-thread sibling window.
    pub fn is_sibling(self) -> bool {
        matches!(self, Self::SiblingActive(_) | Self::SiblingPending(_))
    }

    /// Sibling window handle, if owned by a sibling.
    pub fn sibling_hwnd(self) -> Option<HWND> {
        match self {
            Self::SiblingActive(hwnd) | Self::SiblingPending(hwnd) => Some(hwnd),
            Self::SourceMove { .. } | Self::SourcePending => None,
        }
    }
}

impl InputController {
    /// Claims the current active desktop for this process's input controller.
    /// The tracked window need not be foreground until actual input is requested.
    /// On a background thread, the tracker listens for accessibility drag events
    /// in this window's subtree for the lifetime of the controller. Ordinary
    /// input can begin while that optional subscription is being prepared.
    pub fn new(target: TrackedWindow) -> Result<Self, Error> {
        Self::new_owner(NativeTarget::Window(target))
    }

    fn new_owner(target: NativeTarget) -> Result<Self, Error> {
        let desktop = Desktop::current()?;
        desktop.ensure_active()?;
        let initial = match &target {
            NativeTarget::Window(window) => {
                window.ensure_marked()?;
                window.validate()?;
                vec![window.clone()]
            }
            NativeTarget::Desktop { display, windows } => {
                windows.check()?;
                if display.desktop() != &desktop || windows.input_desktop != desktop {
                    return Err(Error::WrongDesktop);
                }
                display.validate()?;
                Vec::new()
            }
        };
        let mut registry = gates().lock().unwrap_or_else(|p| p.into_inner());
        let gate = registry.entry(desktop.clone()).or_default();
        if gate.active {
            return Err(Error::ControllerBusy);
        }
        if !gate.clean() {
            return Err(Error::CleanupPending);
        }
        gate.active = true;
        drop(registry);
        let drag_interest = match &target {
            NativeTarget::Window(window) => window.observe_drag_actions(&desktop),
            NativeTarget::Desktop { .. } => None,
        };
        let scope = Rc::new(RefCell::new(initial));
        Ok(Self {
            keyboard: KeyboardReceiver::new(NativeKeyboard {
                target,
                scope: scope.clone(),
                desktop: desktop.clone(),
                click_reset: Rc::new(Cell::new(None)),
                sibling_drag_thread: Rc::new(Cell::new(None)),
                foreground: RefCell::new(None),
            }),
            buttons: Buttons::default(),
            synthetic_pointers: pointer::SyntheticPointers::default(),
            pointer_targets: Vec::new(),
            captured_control: None,
            gesture: RefCell::default(),
            system_drag: RefCell::default(),
            retiring_drag: None,
            observe_drag_visuals: false,
            _drag_interest: drag_interest,
            scope,
            desktop,
            _thread: PhantomData,
        })
    }

    /// Shared window identity used for both observation and native input.
    pub fn target(&self) -> &TrackedWindow {
        match &self.keyboard.backend().target {
            NativeTarget::Window(target) => target,
            NativeTarget::Desktop { .. } => unreachable!("desktop wrapper has no window target"),
        }
    }

    /// Replaces the explicitly authorized window scope; no process or owner
    /// relationship implicitly authorizes a window. All 1..=64 distinct targets
    /// must come from the primary target's tracker and include that primary target.
    ///
    /// Adding targets preserves input ownership and the current epoch. Removing
    /// any target first releases all input and invalidates synchronization; send
    /// a fresh keyboard reset afterwards. If validation or cleanup fails, the old
    /// scope remains installed. Cleanup failures retain accepted ownership for retry.
    /// A closed member may be removed; new members must have valid identities.
    pub fn set_targets(&mut self, targets: &[TrackedWindow]) -> Result<(), ControlError> {
        self.update_targets(targets, false)
    }

    /// Updates the authorized family during an application interaction. A disappearing
    /// secondary window preserves the current epoch when either:
    /// - no keys, buttons, capture, or drags are held and foreground remains on the
    ///   retained primary window (preventing hover cards/tooltips/dropdowns closing
    ///   from tearing down synchronization or active text leases), or
    /// - a left drag remains intact on the retained primary window (original press,
    ///   current physical cursor, and native route still belong to the primary window,
    ///   with no other buttons or keys held).
    ///
    /// This method sends no new movement or drop. All later input is validated
    /// against the replacement scope. Other removals use the cleanup and error
    /// semantics of [`Self::set_targets`].
    pub fn set_targets_preserving_root_drag(
        &mut self,
        targets: &[TrackedWindow],
    ) -> Result<(), ControlError> {
        self.update_targets(targets, true)
    }

    fn update_targets(
        &mut self,
        targets: &[TrackedWindow],
        preserve_root_drag: bool,
    ) -> Result<(), ControlError> {
        let validated = (|| {
            if targets.is_empty() || targets.len() > 64 {
                return Err(Error::InvalidTarget("input scope requires 1..=64 windows"));
            }
            if !targets
                .iter()
                .any(|target| target.id() == self.target().id())
            {
                return Err(Error::InvalidTarget(
                    "input scope must retain the primary target",
                ));
            }
            for (index, target) in targets.iter().enumerate() {
                target.ensure_marked()?;
                if !target.same_tracker(self.target()) {
                    return Err(Error::InvalidTarget("input scope spans window trackers"));
                }
                if targets[..index].iter().any(|old| old.id() == target.id()) {
                    return Err(Error::InvalidTarget("duplicate input scope target"));
                }
                // Existing members may have closed while the caller processes
                // retirement. Retaining that identity grants no native access.
                if !self
                    .scope
                    .borrow()
                    .iter()
                    .any(|old| old.id() == target.id())
                {
                    target.validate()?;
                }
            }
            Ok(())
        })();
        validated.map_err(|cause| ControlError {
            cause: ControlFailure::Native(cause),
            cleanup: None,
        })?;
        let removed = self
            .scope
            .borrow()
            .iter()
            .any(|old| !targets.iter().any(|target| target.id() == old.id()));
        if removed
            && !(preserve_root_drag && (self.idle_on_primary() || self.held_on_primary()))
            && let Err(cleanup) = self.release_all()
        {
            return Err(ControlError {
                cause: ControlFailure::Native(Error::CleanupPending),
                cleanup: Some(Box::new(cleanup)),
            });
        }
        *self.scope.borrow_mut() = targets.to_vec();
        Ok(())
    }

    fn idle_on_primary(&self) -> bool {
        let keys = self.keyboard.state();
        if !keys.synchronized
            || !keys.pressed.is_empty()
            || !self.buttons.is_empty()
            || !self.pointer_targets.is_empty()
            || self.captured_control.is_some()
            || self.system_drag.borrow().is_some()
            || self.retiring_drag.is_some()
        {
            return false;
        }
        let mut snapshot = None;
        for attempt in 0..4 {
            match self.target().snapshot() {
                Ok(sample) => {
                    snapshot = Some(sample);
                    break;
                }
                Err(Error::StateChanged) if attempt < 3 => continue,
                Err(_) => return false,
            }
        }
        let Some(current) = snapshot else {
            return false;
        };
        current.foreground
            && current.visible
            && current.enabled
            && !current.minimized
            && self
                .keyboard
                .backend()
                .eligible_target(&current, &keys.pressed)
                .is_ok()
    }

    fn held_on_primary(&self) -> bool {
        let keys = self.keyboard.state();
        let [(Button::Left, PointerTarget::Window(origin, motion))] =
            self.pointer_targets.as_slice()
        else {
            return false;
        };
        if !self.only_left_owned() || !keys.synchronized || origin.id() != self.target().id() {
            return false;
        }
        let mut snapshot = None;
        for attempt in 0..4 {
            match origin.snapshot() {
                Ok(sample) => {
                    snapshot = Some(sample);
                    break;
                }
                Err(Error::StateChanged) if attempt < 3 => continue,
                Err(_) => return false,
            }
        }
        let Some(current) = snapshot else {
            return false;
        };
        let moved = motion.down.is_some_and(|down| {
            current.position_revision != down.position || current.layout_revision != down.layout
        });
        for attempt in 0..4 {
            match self.classify_thread_drag(None, &current, moved) {
                Ok(Some(_)) => return true,
                Ok(None) => break,
                Err(Error::StateChanged) if attempt < 3 => continue,
                Err(_) => break,
            }
        }
        if self
            .keyboard
            .backend()
            .eligible_target(&current, &keys.pressed)
            .is_err()
        {
            return false;
        }
        if !current.foreground || !current.visible || !current.enabled || current.minimized {
            return false;
        }
        if self
            .system_drag
            .borrow_mut()
            .as_mut()
            .is_some_and(|drag| drag.remains_on_root(keys.epoch, &current).is_ok())
        {
            return true;
        }
        // The press began on the primary root itself, not on the owned popup
        // (such as a hover card or tooltip) that just left the family. Retain
        // ownership while capture belongs to this root/thread or is transiently
        // empty, and no foreign window has captured the pointer.
        let Ok(source_gui) = gui_info(current.thread_id) else {
            return false;
        };
        let Ok(fg_gui) = gui_info(0) else {
            return false;
        };
        let own_or_empty = |cap: HWND| cap.0.is_null() || belongs(current.hwnd, cap);
        own_or_empty(source_gui.hwndCapture) && own_or_empty(fg_gui.hwndCapture)
    }

    /// Actual accepted keyboard ownership, including incomplete cleanup.
    pub fn keyboard_state(&self) -> KeyboardState {
        self.keyboard.state()
    }

    /// Enables read-only observation of the system's drag artwork on subsequent
    /// left presses. Disabling also drops artwork observation for the current
    /// press. Input delivery and acceptance are independent of this opt-in.
    pub fn set_drag_visual_observation(&mut self, enabled: bool) {
        self.observe_drag_visuals = enabled;
        if !enabled && let Some(drag) = self.system_drag.get_mut().as_mut() {
            drag.stop_visual();
        }
    }

    /// Returns the live native artwork of this controller's current drag from
    /// its primary window. Recheck on tracker notifications and before using
    /// captured output. A missing result revokes any previously observed image.
    pub fn drag_visual(&self) -> Option<DragVisual> {
        if !self.observe_drag_visuals || !self.owns_button(Button::Left) {
            return None;
        }
        let state = self.keyboard.state();
        if !state.synchronized || self.desktop.ensure_active().is_err() {
            return None;
        }
        self.system_drag
            .borrow_mut()
            .as_mut()?
            .visual(state.epoch, self.target().id())
    }

    /// Whether this controller owns an accepted button DOWN.
    pub fn owns_button(&self, button: Button) -> bool {
        self.buttons.contains(button)
    }

    /// Reports whether the source window's UI queue, the foreground UI queue, or
    /// this controller's witnessed out-of-process drag broker currently holds
    /// native mouse capture for an owned left-button drag on `source`.
    ///
    /// This read-only query sends no window messages and confers no input
    /// authority; subsequent movement or release calls revalidate live capture.
    pub fn has_active_drag_capture(&self, source: &WindowSnapshot) -> bool {
        if gui_info(source.thread_id).is_ok_and(|info| !info.hwndCapture.0.is_null())
            || gui_info(0).is_ok_and(|info| !info.hwndCapture.0.is_null())
        {
            return true;
        }

        self.only_left_owned()
            && self.target().id() == source.id
            && self
                .system_drag
                .borrow()
                .as_ref()
                .and_then(system_drag::Drag::detached_broker_capture)
                .is_some()
    }

    /// Classifies live same-thread window-drag ownership for an owned left
    /// press that began on the primary window (`original` at DOWN, `current`
    /// now). Unifies primary-window moves (`GUI_INMOVESIZE` and app-driven
    /// `SetWindowPos + SetCapture`, including maximized restore-and-drag) and
    /// same-thread sibling window drags (tab tear-out and cross-window merge).
    pub fn thread_drag_owner(
        &self,
        original: &WindowSnapshot,
        current: &WindowSnapshot,
    ) -> Result<Option<ThreadDragOwner>, Error> {
        let moved = current.position_revision != original.position_revision
            || !current.layout_matches(original)
            || (original.maximized && !current.maximized);
        self.classify_thread_drag(Some(original), current, moved)
    }

    fn classify_thread_drag(
        &self,
        original: Option<&WindowSnapshot>,
        current: &WindowSnapshot,
        moved: bool,
    ) -> Result<Option<ThreadDragOwner>, Error> {
        let keys = self.keyboard.state();
        let [(Button::Left, PointerTarget::Window(origin, _))] = self.pointer_targets.as_slice()
        else {
            return Ok(None);
        };
        if !self.only_left_owned()
            || !keys.synchronized
            || origin.id() != self.target().id()
            || origin.id() != current.id
            || original.is_some_and(|orig| orig.id != current.id)
            || self
                .system_drag
                .borrow()
                .as_ref()
                .is_some_and(system_drag::Drag::handed_off)
        {
            return Ok(None);
        }

        self.desktop.ensure_active()?;
        let origin_live = match origin.validate() {
            Ok(()) => true,
            Err(Error::Closed | Error::StaleTarget) => false,
            Err(error) => return Err(error),
        };
        // SAFETY: read-only visibility query on the retained origin HWND.
        // Chrome/Electron hide (`ShowWindow(SW_HIDE)`) a 1-tab window when
        // merging it into a sibling tab strip BEFORE transferring foreground
        // or calling `DestroyWindow`, so `origin_live` is transiently true
        // while `origin_visible` is already false.
        let origin_visible = origin_live && unsafe { IsWindowVisible(origin.hwnd()).as_bool() };
        let owns_sibling_window = |hwnd: HWND| {
            if origin_live {
                origin.owns_thread_capture(hwnd)
            } else {
                origin.owns_cleanup_thread_capture(hwnd)
            }
        };
        self.keyboard
            .backend()
            .check_foreign_modifiers(current.thread_id, &keys.pressed)?;

        let source_gui = gui_info(current.thread_id)?;
        let fg_gui = gui_info(0)?;
        let menu_flags = GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
        if (source_gui.flags & menu_flags).0 != 0 || (fg_gui.flags & menu_flags).0 != 0 {
            return Ok(None);
        }

        // 1. Same-thread sibling inside Windows' native move/size loop.
        let move_hwnd = source_gui.hwndMoveSize;
        if source_gui.flags.contains(GUI_INMOVESIZE)
            && !move_hwnd.0.is_null()
            && move_hwnd != origin.hwnd()
        {
            // SAFETY: Read-only foreground, root ancestor, and visibility queries.
            let (foreground, root, visible) = unsafe {
                (
                    GetForegroundWindow(),
                    GetAncestor(move_hwnd, GA_ROOT),
                    IsWindowVisible(move_hwnd).as_bool(),
                )
            };
            if root == move_hwnd && owns_sibling_window(move_hwnd)? {
                if source_gui.hwndCapture == move_hwnd
                    && fg_gui.hwndCapture == move_hwnd
                    && fg_gui.hwndMoveSize == move_hwnd
                    && foreground == move_hwnd
                    && visible
                {
                    return Ok(Some(ThreadDragOwner::SiblingActive(move_hwnd)));
                }
                return Ok(Some(ThreadDragOwner::SiblingPending(move_hwnd)));
            }
            return Ok(None);
        }

        // SAFETY: Read-only foreground query on this controller's desktop.
        let foreground = unsafe { GetForegroundWindow() };

        // 2. Primary window itself translating (either GUI_INMOVESIZE or
        //    app-driven SetWindowPos + live capture, e.g. 1-tab window drag,
        //    including maximized drag-to-restore while WS_MAXIMIZE is still
        //    clearing or once restored).
        if origin_visible
            && current.foreground
            && foreground == origin.hwnd()
            && current.visible
            && current.enabled
            && !current.minimized
        {
            let layout_eligible = match original {
                Some(orig) if current.maximized => orig.maximized && moved,
                Some(orig) => {
                    orig.maximized
                        || current.layout_matches(orig)
                        || (current.position_revision != orig.position_revision
                            && is_dpi_rounded_translation(orig.window, current.window))
                }
                None => !current.maximized,
            };
            if layout_eligible {
                if source_gui.flags.contains(GUI_INMOVESIZE) && move_hwnd == origin.hwnd() {
                    if source_gui.hwndCapture == origin.hwnd()
                        && fg_gui.hwndCapture == origin.hwnd()
                    {
                        return Ok(Some(ThreadDragOwner::SourceMove { native_loop: true }));
                    }
                    if source_gui.hwndCapture.0.is_null() && fg_gui.hwndCapture.0.is_null() {
                        return Ok(Some(ThreadDragOwner::SourcePending));
                    }
                }
                if moved {
                    let source_cap = source_gui.hwndCapture;
                    let fg_cap = fg_gui.hwndCapture;
                    if !source_cap.0.is_null()
                        && source_cap == fg_cap
                        && belongs(origin.hwnd(), source_cap)
                    {
                        return Ok(Some(ThreadDragOwner::SourceMove { native_loop: false }));
                    }
                    // Transient gap (e.g. ReleaseCapture right before
                    // SendMessage(WM_SYSCOMMAND, SC_MOVE)) with no foreign capture.
                    if source_cap.0.is_null() && fg_cap.0.is_null() {
                        return Ok(Some(ThreadDragOwner::SourcePending));
                    }
                }
            }
            return Ok(None);
        }

        // 3. Same-thread visible top-level sibling outside the primary window's
        //    owned family (active capture/tab-strip drag or pending transition).
        //    Intentionally permits `!current.visible` because dragging a 1-tab
        //    window into another window's tab strip hides the empty origin root
        //    while the same UI thread continues the drag on the target window.
        let candidate = if !foreground.0.is_null() {
            foreground
        } else {
            source_gui.hwndActive
        };
        if candidate.0.is_null() || candidate == origin.hwnd() {
            // Brief foreground gap while a same-thread sibling closes/re-docks
            // back into the original root window (GetForegroundWindow() is
            // transiently NULL while our UI thread holds active/capture state).
            if origin_visible
                && foreground.0.is_null()
                && current.visible
                && current.enabled
                && !current.minimized
                && (source_gui.hwndActive == origin.hwnd()
                    || belongs(origin.hwnd(), source_gui.hwndCapture))
                && (fg_gui.hwndCapture.0.is_null()
                    || origin.owns_thread_capture(fg_gui.hwndCapture)?)
            {
                return Ok(Some(ThreadDragOwner::SourcePending));
            }
            // Hidden- or dead-origin transition: the origin HWND just hid or
            // closed mid-drag (e.g. a 1-tab Chrome window merging into a
            // sibling tab strip calls `ShowWindow(SW_HIDE)` before activating
            // the sibling or calling `DestroyWindow`), so foreground/active
            // may still point at the hidden origin or transiently be NULL while
            // the exact same live process & UI thread transfers capture to a
            // sibling. Any foreign foreground or capture is rejected at once.
            if !origin_visible
                && origin.process_alive()
                && (foreground.0.is_null() || foreground == origin.hwnd())
                && (fg_gui.hwndCapture.0.is_null()
                    || fg_gui.hwndCapture == origin.hwnd()
                    || (origin_live && belongs(origin.hwnd(), fg_gui.hwndCapture))
                    || owns_sibling_window(fg_gui.hwndCapture)?)
            {
                return Ok(Some(ThreadDragOwner::SiblingPending(HWND::default())));
            }
            return Ok(None);
        }
        if origin_live
            && self
                .scope
                .borrow()
                .iter()
                .any(|member| member.hwnd() == candidate)
        {
            return Ok(None);
        }

        // SAFETY: Read-only root ancestor and visibility queries on the candidate handle.
        let (root, visible) = unsafe {
            (
                GetAncestor(candidate, GA_ROOT),
                IsWindowVisible(candidate).as_bool(),
            )
        };
        if root != candidate || !visible || !owns_sibling_window(candidate)? {
            return Ok(None);
        }
        if !fg_gui.hwndCapture.0.is_null() && !owns_sibling_window(fg_gui.hwndCapture)? {
            return Ok(None);
        }

        if foreground == candidate
            && !source_gui.hwndCapture.0.is_null()
            && source_gui.hwndCapture == fg_gui.hwndCapture
            && belongs(candidate, source_gui.hwndCapture)
        {
            return Ok(Some(ThreadDragOwner::SiblingActive(candidate)));
        }

        Ok(Some(ThreadDragOwner::SiblingPending(candidate)))
    }

    /// Moves the physical pointer in screen coordinates during an active
    /// same-thread window drag (`ThreadDragOwner::SourceMove` or
    /// `ThreadDragOwner::SiblingActive`), clamping to reachable monitor and
    /// clip-cursor bounds. Returns `Ok(None)` without injecting input or
    /// releasing buttons if geometry or drag ownership is mid-transition
    /// (including prewrite `Error::StateChanged`).
    pub fn try_move_thread_drag(
        &mut self,
        epoch: u64,
        original: &WindowSnapshot,
        geometry: &WindowSnapshot,
        point: ScreenPoint,
    ) -> Result<Option<ScreenPoint>, ControlError> {
        self.check_epoch(epoch)?;
        if !self.only_left_owned() {
            return Err(ControlError {
                cause: ControlFailure::Native(Error::StaleInput),
                cleanup: None,
            });
        }

        let result = (|| {
            for button in Button::ALL {
                if !self.buttons.contains(button)
                    // SAFETY: Fixed physical button VK; read-only state check.
                    && unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0
                {
                    return Err(Error::ForeignInput(button.virtual_key()));
                }
            }

            // Screen-space thread drags intentionally move the window and update
            // sibling/root animations; validate live identity and active thread-
            // drag ownership rather than demanding static pre-move revisions.
            // If a single-tab origin HWND closed mid-drag after transferring
            // capture to a live same-thread sibling (e.g. Chrome tab re-dock),
            // continue routing screen-space moves solely while SiblingActive holds.
            let sample = self
                .keyboard
                .backend()
                .find(geometry.id)
                .and_then(|target| target.snapshot());
            let (current, origin_closed) = match sample {
                Err(Error::Closed | Error::StaleTarget) => (original.clone(), true),
                other => {
                    let Some(current) = observed_move_geometry(other, true)? else {
                        return Ok(None);
                    };
                    (current, false)
                }
            };
            if current.id != original.id {
                return Err(Error::StaleTarget);
            }
            let owner = match self.thread_drag_owner(original, &current) {
                Ok(Some(owner)) if owner.is_active() && (!origin_closed || owner.is_sibling()) => {
                    owner
                }
                Ok(None) if origin_closed => return Err(Error::Closed),
                Ok(_) | Err(Error::StateChanged) => return Ok(None),
                Err(error) => return Err(error),
            };

            let _dpi = DpiScope::new()?;
            let destination = root_motion::reachable(
                POINT {
                    x: point.x,
                    y: point.y,
                },
                &current,
                None,
            )?;
            let prepared = PreparedMotion {
                input: absolute_motion(destination)?,
                window: current.id,
                destination: MotionDestination {
                    point: destination,
                    translation_revision: None,
                    system_receiver: false,
                    source_motion: None,
                },
            };
            match self.thread_drag_owner(original, &current) {
                Ok(Some(live)) if live == owner => {}
                Ok(None) if origin_closed => return Err(Error::Closed),
                Ok(_) | Err(Error::StateChanged) => return Ok(None),
                Err(error) => return Err(error),
            }
            self.inject_pointer_motion(prepared).map(Some)
        })();

        result.map_err(|error| self.fail(error))
    }

    /// Releases the owned left button at `expected` to commit a same-thread
    /// window drag (`SourceMove`, `SiblingActive`, or a post-translation
    /// `SourcePending` with no foreign capture). Returns `Ok(false)` without
    /// releasing buttons on prewrite observation races (`Error::StateChanged`).
    pub fn try_release_thread_drag(
        &mut self,
        epoch: u64,
        original: &WindowSnapshot,
        geometry: &WindowSnapshot,
        expected: ScreenPoint,
    ) -> Result<bool, ControlError> {
        self.check_epoch(epoch)?;
        if !self.only_left_owned() {
            return Err(self.fail(Error::StaleInput));
        }

        let result = (|| {
            let sample = self
                .keyboard
                .backend()
                .find(geometry.id)
                .and_then(|target| target.snapshot());
            let (current, origin_closed) = match sample {
                Err(Error::Closed | Error::StaleTarget) => (original.clone(), true),
                other => {
                    let Some(current) = observed_move_geometry(other, true)? else {
                        return Ok(false);
                    };
                    (current, false)
                }
            };
            if current.id != original.id {
                return Err(Error::StaleTarget);
            }
            match self.thread_drag_owner(original, &current) {
                Ok(Some(ThreadDragOwner::SiblingActive(_))) => {}
                Ok(Some(ThreadDragOwner::SourceMove { .. } | ThreadDragOwner::SourcePending))
                    if !origin_closed => {}
                Ok(None) if origin_closed => return Err(Error::Closed),
                Ok(_) | Err(Error::StateChanged) => return Ok(false),
                Err(error) => return Err(error),
            }

            let _dpi = DpiScope::new()?;
            let cursor = self.held_drag_cursor()?;
            if cursor.x != expected.x
                || cursor.y != expected.y
                || self
                    .system_drag
                    .borrow()
                    .as_ref()
                    .is_some_and(|drag| drag.last_point() != cursor)
            {
                return Err(Error::StaleGeometry);
            }
            self.submit_button_up(Button::Left).map(|()| true)
        })();

        result.map_err(|error| self.fail(error))
    }

    /// Starts the user's explicit click on a visible, enabled target that need
    /// not yet be foreground. Never call this for hover, focus, or a synthetic
    /// activation gesture: it inserts exactly the requested real button DOWN.
    ///
    /// `sequence` and `epoch` describe a fresh standalone keyboard reset. Older
    /// requests leave current ownership unchanged. A fresh request cleans all
    /// previous ownership, validates the exact supplied geometry and rejects
    /// foreign keys, buttons or capture before preparing z-order. Temporary
    /// owner-family topmost flags are restored before the native hit test and
    /// DOWN. Cross-process owner families are not supported.
    ///
    /// Success means the reset and one DOWN were accepted, with the button owned
    /// for subsequent [`Self::button`] UP or cancellation. Return `sequence` and
    /// this state to the sender. Do not reset again after this method: doing so
    /// cancels the new drag. Windows/the application decides whether the click
    /// activates the target or is consumed by WM_MOUSEACTIVATE. Ordinary input
    /// still requires actual foreground; accepted DOWN is not an activation ACK.
    ///
    /// Preparation can change z-order but never synthesizes modifiers, an extra
    /// click, SetForegroundWindow, or a shared input queue. SetWindowPos can call
    /// the target synchronously; Windows provides no bounded synchronous variant.
    /// On error, inspect [`Self::keyboard_state`] and the cleanup result rather
    /// than replaying DOWN. All OS checks retain SendInput's documented races.
    pub fn begin_click(
        &mut self,
        sequence: u64,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        button: Button,
    ) -> Result<KeyboardState, ControlError> {
        // The receiver owns sequence/epoch validation. In particular, run its
        // stale check before touching any newer keyboard or pointer ownership.
        let idle = self.buttons.is_empty() && self.keyboard.state().pressed.is_empty();
        let scope = ClickReset::new(
            self.keyboard.backend().click_reset.clone(),
            ClickTarget::Window(geometry.id),
        );
        let reset = self.keyboard(sequence, &[KeyboardEvent::KeyboardReset { epoch }]);
        drop(scope);
        reset?;
        let result = (|| {
            let target = self.keyboard.backend().find(geometry.id)?;
            let before = target.snapshot()?;
            self.keyboard.backend().eligible_target(&before, &[])?;
            self.foreign_click_input(&before)?;
            check_geometry(geometry, &before)?;
            let screen = screen_point(&before, point)?;
            if !before.window.contains(screen.x, screen.y) {
                return Err(Error::OutsideTarget);
            }
            let _dpi = DpiScope::new()?;
            self.check_press_display(&before, screen, idle)?;
            crate::click::raise(&target, before.pid, screen)?;
            // Raising can deliver our own z-order events. Accept only unchanged
            // physical layout/position and a still-eligible, strongly held target.
            let current = target.snapshot()?;
            self.keyboard.backend().eligible_target(&current, &[])?;
            self.foreign_click_input(&current)?;
            if current.position_revision != before.position_revision
                || !current.layout_matches(&before)
                || current.client != before.client
            {
                return Err(Error::StaleGeometry);
            }
            let mut drag = if button == Button::Left {
                system_drag::Drag::arm(
                    target.clone(),
                    current.thread_id,
                    epoch,
                    screen_point(&current, point)?,
                    self.observe_drag_visuals,
                )
            } else {
                None
            };
            // Optional event arming does not touch the HWND or yield through an
            // APP message. Keep the ordinary final physical hit/capture check.
            let motion = self.absolute_mouse(&current, point)?;
            self.buttons.set(
                button,
                true,
                &mut NativeButtons {
                    desktop: &self.desktop,
                    motion: Some(motion),
                },
            )?;
            self.captured_control = None;
            self.pointer_targets.push((
                button,
                PointerTarget::Window(target, WindowMotion::new(geometry)),
            ));
            if let Some(drag) = &mut drag {
                drag.committed();
            }
            *self.system_drag.borrow_mut() = drag;
            Ok(())
        })();
        result.map_err(|error| self.fail(error))?;
        Ok(self.keyboard.state())
    }

    fn active_sibling_drag_thread(&self, events: &[KeyboardEvent]) -> Option<u32> {
        if !self.only_left_owned() || events.is_empty() {
            return None;
        }
        let all_drag_safe = events.iter().all(|event| {
            matches!(
                event,
                KeyboardEvent::KeyEvent { key, down, .. }
                    if !down || matches!(key.virtual_key, 0x10..=0x12 | 0x1B | 0xA0..=0xA5)
            )
        });
        if !all_drag_safe {
            return None;
        }
        let NativeTarget::Window(origin) = &self.keyboard.backend().target else {
            return None;
        };
        // SAFETY: Read-only foreground, root, visibility, and thread queries.
        let (fg, root, visible, fg_tid) = unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return None;
            }
            (
                fg,
                GetAncestor(fg, GA_ROOT),
                IsWindowVisible(fg).as_bool(),
                GetWindowThreadProcessId(fg, None),
            )
        };
        if fg == origin.hwnd() || root != fg || !visible || fg_tid == 0 {
            return None;
        }
        let owns_sibling = match origin.validate() {
            Ok(()) => origin.owns_thread_capture(fg).unwrap_or(false),
            Err(Error::Closed | Error::StaleTarget) if origin.process_alive() => {
                origin.owns_cleanup_thread_capture(fg).unwrap_or(false)
            }
            Err(_) => false,
        };
        if !owns_sibling {
            return None;
        }
        let fg_gui = gui_info(0).ok()?;
        if fg_gui.hwndCapture.0.is_null() || !belongs(fg, fg_gui.hwndCapture) {
            return None;
        }
        Some(fg_tid)
    }

    /// Processes an ordered batch and returns the receiver state to acknowledge.
    /// A reset also releases all pointer buttons before becoming usable.
    pub fn keyboard(
        &mut self,
        sequence: u64,
        events: &[KeyboardEvent],
    ) -> Result<KeyboardState, ControlError> {
        let old_epoch = self.keyboard.state().epoch;
        let _sibling_guard = self.active_sibling_drag_thread(events).map(|thread_id| {
            SiblingDragKeyboard::new(
                self.keyboard.backend().sibling_drag_thread.clone(),
                thread_id,
            )
        });
        let result = self.keyboard.apply(sequence, events);
        match result {
            Ok(state) => {
                if state.epoch != old_epoch
                    && let Err(error) = self.release_pointer()
                {
                    return Err(self.fail(error));
                }
                Ok(self.keyboard.state())
            }
            Err(error) => {
                let stale = matches!(error.cause, ReceiveFailure::StaleBatch);
                let cleanup = if stale {
                    None
                } else {
                    self.release_all().err().map(Box::new)
                };
                Err(ControlError {
                    cause: ControlFailure::Keyboard(error),
                    cleanup,
                })
            }
        }
    }

    /// Moves the shared system pointer, validating the exact observed geometry.
    /// Outside-client moves require an owned button and native target capture.
    ///
    /// When no mouse buttons are owned (`idle`), validation tolerates
    /// non-geometric `input_revision` drift (title, tooltip, hover-card
    /// WinEvents) while strictly enforcing foreground/overlay eligibility,
    /// exact live geometry/layout/position, no foreign buttons, and
    /// unobstructed `WindowFromPoint`, and pre-injection rejection preserves
    /// keyboard ownership without tearing down the input epoch. Held-button
    /// moves keep strict `input_revision` and drag-capture invariants.
    pub fn move_pointer(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<(), ControlError> {
        self.check_epoch(epoch)?;
        if self.buttons.is_empty() {
            let motion = (|| {
                let current = self.wheel_geometry(geometry)?;
                self.absolute_mouse(&current, point)
            })();
            let motion = match motion {
                Ok(motion) => motion,
                Err(error) => {
                    // Pre-injection validation failed with no buttons held and
                    // zero native input submitted; preserve keyboard ownership
                    // so normal hover/move traffic cannot revoke the epoch.
                    return Err(ControlError {
                        cause: ControlFailure::Native(error),
                        cleanup: None,
                    });
                }
            };
            self.captured_control = None;
            return inject_mouse(motion).map_err(|error| self.fail(error));
        }
        let result = self
            .prepare_pointer_move(
                epoch,
                geometry,
                point,
                false,
                MotionBounds::Held(HeldPointerBounds::Exact),
            )
            .and_then(|motion| self.inject_pointer_motion(motion.ok_or(Error::StateChanged)?));
        result.map(|_| ()).map_err(|error| self.fail(error))
    }

    /// Attempts one movement for the original window's synchronized, held left button.
    ///
    /// Unlike [`Self::move_pointer`], this method can report
    /// [`HeldPointerMove::AwaitingObservation`] before native input submission,
    /// leaving the press owned. Wait for a tracker change, revalidate the same
    /// gesture and recompute its client point against the fresh window before
    /// trying again. Keep the wait bounded and retain the order of moves and UP.
    /// On loss of the gesture or its deadline, use [`Self::release_all`].
    /// A native submission error is terminal and uses normal controller cleanup.
    pub fn try_move_held_pointer(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<HeldPointerMove, ControlError> {
        self.try_move_held_pointer_with_receipt(epoch, geometry, point, HeldPointerBounds::Exact)
            .map(HeldPointerMove::from_submission)
    }

    /// Attempts a held movement, clamping ordinary routing to the client area.
    ///
    /// Pass the user's original, unclamped client point. The controller selects
    /// the destination from fresh geometry and the actual capture route. A
    /// witnessed system drag must accept that original point inside the root;
    /// an outside intent is rejected, never converted to a drop at its edge.
    /// Native root resizing which needs outside-client positions should use
    /// [`Self::try_move_held_pointer`] instead. Observation waits and cleanup
    /// have the same semantics as that method.
    pub fn try_move_held_pointer_within_client(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<HeldPointerMove, ControlError> {
        self.try_move_held_pointer_with_receipt(
            epoch,
            geometry,
            point,
            HeldPointerBounds::OrdinaryClient,
        )
        .map(HeldPointerMove::from_submission)
    }

    /// Attempts one held movement and reports the routed physical screen point
    /// used to construct the input accepted by Windows. The receiving APP may
    /// process that movement later. Observe the window separately for its result.
    ///
    /// `Ok(None)` means no input was submitted. Retain the same press and deadline
    /// and follow the observation rules in [`Self::try_move_held_pointer`].
    /// An error follows the ordinary controller cleanup path.
    pub fn try_move_held_pointer_with_receipt(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        bounds: HeldPointerBounds,
    ) -> Result<Option<ScreenPoint>, ControlError> {
        self.try_held_move(epoch, geometry, point, MotionBounds::Held(bounds))
    }

    /// Updates a press mapped to one window, using the original signed point.
    ///
    /// Ordinary capture follows [`HeldPointerBounds::OrdinaryWindow`] so
    /// nonclient controls (classic scrollbars and menu bars) remain reachable
    /// during drags. During a witnessed system drag a move outside the source
    /// client suspends motion without injecting a fitted pixel. Pass subsequent
    /// movements in order, including the actual return to the source.
    /// [`SourcePointerMove::OutsideSource`] supplies no screen position for a
    /// release. This operation never cancels or completes a native data
    /// transfer. Observation waits, epoch checks and failure cleanup follow
    /// [`Self::try_move_held_pointer`].
    pub fn try_move_held_pointer_in_source(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<SourcePointerMove, ControlError> {
        self.check_epoch(epoch)?;
        if point.x < 0
            || point.y < 0
            || point.x as u32 >= geometry.client.width()
            || point.y as u32 >= geometry.client.height()
        {
            match self.park_system_drag(epoch, geometry, point) {
                Ok(true) => return Ok(SourcePointerMove::OutsideSource),
                Ok(false) => {}
                Err(Error::StateChanged | Error::StaleGeometry) => {
                    return Ok(SourcePointerMove::AwaitingObservation);
                }
                Err(error) => return Err(self.fail(error)),
            }
        }
        self.try_move_held_pointer_with_receipt(
            epoch,
            geometry,
            point,
            HeldPointerBounds::OrdinaryWindow,
        )
        .map(|receipt| match receipt {
            Some(point) => SourcePointerMove::Submitted(point),
            None => SourcePointerMove::AwaitingObservation,
        })
    }

    fn park_system_drag(
        &self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<bool, Error> {
        let [(Button::Left, PointerTarget::Window(origin, _))] = self.pointer_targets.as_slice()
        else {
            return Ok(false);
        };
        if origin.id() != geometry.id || !self.only_left_owned() {
            return Ok(false);
        }
        let current = self.pointer_geometry(geometry)?;
        let requested = screen_point(&current, point)?;
        if current.client.contains(requested.x, requested.y) {
            return Err(Error::StaleGeometry);
        }
        let captures = [
            gui_info(current.thread_id)?.hwndCapture,
            gui_info(0)?.hwndCapture,
        ];
        let route = system_drag::capture_route_with_broker(
            captures,
            || {
                self.system_drag
                    .borrow()
                    .as_ref()
                    .and_then(system_drag::Drag::detached_broker_capture)
            },
            |hwnd| self.keyboard.backend().contains_native(hwnd),
        )?;
        let system_drag::CaptureRoute::System(receiver) = route else {
            return Ok(false);
        };
        self.system_drag
            .borrow_mut()
            .as_mut()
            .ok_or(Error::OutsideTarget)?
            .park(epoch, &current, receiver)?;
        Ok(true)
    }

    /// Moves the held pointer for a native root window move or resize, reporting
    /// the submitted screen pixel. A confirmed root move/size loop stops at the
    /// reachable display edge and can continue when the pointer moves back.
    /// For a verified translation, pass the original grip in client coordinates
    /// to keep the client area in its monitor's work area. An oversized axis can
    /// pan between its two edges. Pass `None` for an undecided loop or resize.
    /// Other capture routes validate the original, unprojected point as in
    /// [`HeldPointerBounds::Exact`]. Ownership, observation waits and cleanup
    /// follow [`Self::try_move_held_pointer_with_receipt`].
    pub fn try_move_held_window_on_screen(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        move_grip: Option<ClientPoint>,
    ) -> Result<Option<ScreenPoint>, ControlError> {
        self.try_held_move(
            epoch,
            geometry,
            point,
            MotionBounds::NativeMoveSize {
                move_grip,
                location_frame: None,
            },
        )
    }

    /// Continues a captured native translation when Windows announced the
    /// presented position again after the frame was made. Supply the snapshot
    /// of that frame, a fresh snapshot and the original client-space grip.
    /// Both snapshots must have the exact same placement and layout revisions.
    /// Only root location notifications may separate them. The held button and
    /// both native capture queues must still belong to the original moving root.
    /// A changed receiver never routes this MOVE to a child or a data drag.
    /// Waits and cleanup follow [`Self::try_move_held_pointer_with_receipt`].
    pub fn try_continue_captured_translation(
        &mut self,
        epoch: u64,
        presented: &WindowSnapshot,
        current: &WindowSnapshot,
        point: ClientPoint,
        grip: ClientPoint,
    ) -> Result<Option<ScreenPoint>, ControlError> {
        self.try_held_move(
            epoch,
            current,
            point,
            MotionBounds::NativeMoveSize {
                move_grip: Some(grip),
                location_frame: Some(CapturedFrame {
                    presented,
                    motion: None,
                }),
            },
        )
    }

    /// Continues a held native window translation, including a return to the
    /// exact rectangle of a presented frame after intervening translations.
    /// A revisited frame can show this button's original placement, or a
    /// position presented during its captured translation. For the original
    /// placement, continuity is checked from the first submitted captured
    /// translation. For later placements it covers both the frame and the most
    /// recent captured MOVE. Capture, menu and non-location changes invalidate
    /// that interval. The destination is rechecked against live capture.
    /// Other semantics follow [`Self::try_continue_captured_translation`].
    pub fn try_translate_from_captured_frame(
        &mut self,
        epoch: u64,
        presented: &WindowSnapshot,
        current: &WindowSnapshot,
        point: ClientPoint,
        grip: ClientPoint,
    ) -> Result<Option<ScreenPoint>, ControlError> {
        let motion = self
            .pointer_targets
            .iter()
            .find_map(|(button, target)| match target {
                PointerTarget::Window(root, motion)
                    if *button == Button::Left && root.id() == current.id =>
                {
                    Some(*motion)
                }
                _ => None,
            });
        self.try_held_move(
            epoch,
            current,
            point,
            MotionBounds::NativeMoveSize {
                move_grip: Some(grip),
                location_frame: Some(CapturedFrame { presented, motion }),
            },
        )
    }

    fn try_held_move(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        bounds: MotionBounds<'_>,
    ) -> Result<Option<ScreenPoint>, ControlError> {
        self.check_epoch(epoch)?;
        let original = self.pointer_targets.iter().any(|(button, target)| {
            *button == Button::Left
                && matches!(target, PointerTarget::Window(root, _) if root.id() == geometry.id)
        });
        if !original || !self.only_left_owned() {
            return Err(ControlError {
                cause: ControlFailure::Native(Error::StaleInput),
                cleanup: None,
            });
        }
        let result = submit_held_move(
            self.prepare_pointer_move(epoch, geometry, point, true, bounds),
            |motion| self.inject_pointer_motion(motion),
        );
        result.map_err(|error| self.fail(error))
    }

    /// Presses a physical button with its position in one native input record.
    /// An owned UP checks the original desktop and rejects unrecognized capture,
    /// even after geometry/focus changed. A witnessed system drag may complete
    /// only at the actual cursor inside its still-authorized original root.
    /// Its point is ignored; preceding ordered moves determine the release position.
    pub fn button(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        button: Button,
        down: bool,
    ) -> Result<(), ControlError> {
        if !down {
            return self.release_button_with_endpoint(epoch, button, || None);
        }
        self.check_epoch(epoch)?;
        let result = (|| {
            let newly_owned = !self.buttons.contains(button);
            let mut drag = None;
            let prepared = if newly_owned {
                let current = self.pointer_geometry(geometry)?;
                let target = self.keyboard.backend().find(geometry.id)?;
                self.check_press_display(
                    &current,
                    screen_point(&current, point)?,
                    self.buttons.is_empty() && self.keyboard.state().pressed.is_empty(),
                )?;
                if button == Button::Left {
                    drag = system_drag::Drag::arm(
                        target.clone(),
                        current.thread_id,
                        epoch,
                        screen_point(&current, point)?,
                        self.observe_drag_visuals,
                    );
                }
                Some((self.absolute_mouse(&current, point)?, target))
            } else {
                None
            };
            self.buttons.set(
                button,
                down,
                &mut NativeButtons {
                    desktop: &self.desktop,
                    motion: prepared.as_ref().map(|(motion, _)| *motion),
                },
            )?;
            if let Some((_, target)) = prepared {
                self.captured_control = None;
                self.pointer_targets.push((
                    button,
                    PointerTarget::Window(target, WindowMotion::new(geometry)),
                ));
            }
            if let Some(drag) = &mut drag {
                drag.committed();
            }
            if newly_owned || !self.buttons.contains(Button::Left) {
                *self.system_drag.borrow_mut() = drag;
            }
            Ok(())
        })();
        result.map_err(|error| self.fail(error))
    }

    /// Releases a button, consulting the presented UP position only for a
    /// source-only system drag. The callback maps the user's release to a
    /// window and physical screen pixel, or returns `None` for an unavailable
    /// mapping. This does not move the pointer. The validated receiver must
    /// already have received a MOVE to that pixel in the same window.
    /// Ordinary releases, including native move/size loops, do not call it.
    pub fn release_button_with_endpoint(
        &mut self,
        epoch: u64,
        button: Button,
        presented: impl FnOnce() -> Option<(WindowId, ScreenPoint)>,
    ) -> Result<(), ControlError> {
        self.check_epoch(epoch)?;
        let result = (|| {
            if self.buttons.contains(button) {
                self.check_button_up(epoch, button, None, presented)?;
            }
            self.submit_button_up(button)
        })();
        result.map_err(|error| self.fail(error))
    }

    /// Releases the owned left button after an ordered content drag reached
    /// its final submitted screen pixel. The original root must still own the
    /// hit at that pixel. Without a drop-target ENTER, a witnessed system
    /// drag can end on the source's own thread only after the same receiver
    /// took the final movement. The application determines the drop outcome.
    /// `Ok(false)` means no native input was submitted. Keep the same press and
    /// deadline and wait for a tracker change. A submission error is terminal.
    pub fn try_release_held_left_at(
        &mut self,
        epoch: u64,
        window: WindowId,
        point: ScreenPoint,
    ) -> Result<bool, ControlError> {
        self.check_epoch(epoch)?;
        if !self.only_left_owned() {
            return Err(self.fail(Error::StaleInput));
        }
        match self.check_button_up(epoch, Button::Left, Some((window, point)), || None) {
            Ok(()) => self.submit_button_up(Button::Left).map(|()| true),
            Err(Error::CleanupPending | Error::StateChanged) => return Ok(false),
            Err(error) => Err(error),
        }
        .map_err(|error| self.fail(error))
    }

    fn submit_button_up(&mut self, button: Button) -> Result<(), Error> {
        self.captured_control = None;
        self.buttons.set(
            button,
            false,
            &mut NativeButtons {
                desktop: &self.desktop,
                motion: None,
            },
        )?;
        self.pointer_targets.retain(|(owned, _)| *owned != button);
        if !self.buttons.contains(Button::Left) {
            self.system_drag.borrow_mut().take();
        }
        Ok(())
    }

    /// Positions the pointer and sends raw signed wheel units in one record;
    /// 120 is one Windows wheel detent.
    pub fn wheel(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        delta: i16,
        horizontal: bool,
    ) -> Result<(), ControlError> {
        self.check_epoch(epoch)?;
        let idle = self.buttons.is_empty();
        let motion = (|| {
            let current = if idle {
                self.wheel_geometry(geometry)?
            } else {
                self.pointer_geometry(geometry)?
            };
            self.absolute_mouse(&current, point)
        })();
        let motion = match motion {
            Ok(motion) => motion,
            Err(error) if idle => {
                // Pre-injection validation failed with no buttons held and zero
                // native input submitted; preserve keyboard ownership so normal
                // scrolling cannot trigger full input-epoch revocation.
                return Err(ControlError {
                    cause: ControlFailure::Native(error),
                    cleanup: None,
                });
            }
            Err(error) => return Err(self.fail(error)),
        };
        inject_mouse(MOUSEINPUT {
            mouseData: i32::from(delta) as u32,
            dwFlags: motion.dwFlags
                | if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
            ..motion
        })
        .map_err(|error| self.fail(error))
    }

    /// Inject an atomic multi-touch (`PT_TOUCH`) or stylus/pen (`PT_PEN`) frame
    /// in physical screen coordinates while synchronized on this epoch.
    pub fn pointer_frame(
        &mut self,
        epoch: u64,
        device: SyntheticPointerDevice,
        contacts: &[PointerContactInput],
    ) -> Result<(), ControlError> {
        self.check_epoch(epoch)?;
        let result = (|| {
            self.desktop.ensure_active()?;
            self.synthetic_pointers.inject(device, contacts)
        })();
        result.map_err(|error| self.fail(error))
    }

    /// Establish a fresh input epoch and inject the opening touch or pen frame
    /// in one atomic step (parallel to [`Self::begin_click`] for mouse).
    pub fn begin_pointer(
        &mut self,
        sequence: u64,
        epoch: u64,
        device: SyntheticPointerDevice,
        contacts: &[PointerContactInput],
    ) -> Result<KeyboardState, ControlError> {
        self.keyboard(sequence, &[KeyboardEvent::KeyboardReset { epoch }])?;
        self.pointer_frame(epoch, device, contacts)?;
        Ok(self.keyboard_state())
    }

    /// Whether this controller currently owns any live synthetic touch or pen contacts.
    pub fn has_active_pointer_contacts(&self) -> bool {
        self.synthetic_pointers.has_active_contacts()
    }

    /// Invalidates synchronization and attempts accepted key/button UPs.
    /// Cancels native capture before mouse UPs. Window scopes request a 100 ms
    /// native timeout, which Windows may ignore for shared input queues.
    /// Desktop gestures await an asynchronous WM_CANCELMODE completion before
    /// posting Escape if needed. Each thread that sends or recovers cancellation
    /// must keep pumping its messages while its callbacks remain pending,
    /// including after controller Drop. Admission or
    /// elapsed time never counts as confirmation that cancellation was processed.
    /// If cancellation fails, buttons remain owned instead of completing a click.
    /// Failed releases stay owned and can be retried on the original desktop.
    pub fn release_all(&mut self) -> Result<(), CleanupError> {
        self.captured_control = None;
        let synthetic_pointer = self.synthetic_pointers.release_all().err();
        let keyboard = self.keyboard.release_all().err();
        let pointer = self.release_pointer().err().or(synthetic_pointer);
        if keyboard.is_none() && pointer.is_none() {
            Ok(())
        } else {
            Err(CleanupError { keyboard, pointer })
        }
    }

    /// Retries releases left by a dropped controller on this active desktop.
    /// Fails while a live controller exists. Retained cancellation requests resume
    /// without replaying accepted Escape messages, followed only by owned UPs.
    /// Desktop callbacks require every sending thread to remain alive and pump
    /// messages. Recovery can send a new request on its own thread; it must pump
    /// that thread too and cannot dispatch a previous thread's callbacks.
    pub fn recover_pending() -> Result<(), CleanupError> {
        // An empty quarantine is already clean, even if Windows has since
        // switched to its lock/UAC desktop. Each actual UP below still checks
        // the original active desktop immediately before native injection.
        let desktop = Desktop::current().map_err(|e| CleanupError {
            keyboard: None,
            pointer: Some(e),
        })?;
        let mut recovery = {
            let mut registry = gates().lock().unwrap_or_else(|p| p.into_inner());
            let Some(gate) = registry.get_mut(&desktop) else {
                return Ok(());
            };
            if gate.active {
                return Err(CleanupError {
                    keyboard: None,
                    pointer: Some(Error::ControllerBusy),
                });
            }
            let pending = std::mem::take(gate);
            gate.active = true;
            Recovery {
                desktop: desktop.clone(),
                gate: pending,
            }
        };
        let gate = &mut recovery.gate;
        let mut keyboard = None;
        let mut masked = false;
        let needs_mask = gate
            .keys
            .iter()
            .any(|key| matches!(key.virtual_key, 0x12 | 0x5B | 0x5C | 0xA4 | 0xA5));
        for index in (0..gate.keys.len()).rev() {
            let key = gate.keys[index];
            let result = desktop.ensure_active().and_then(|()| {
                if needs_mask && !masked {
                    masked = true;
                    let _ = inject_menu_mask();
                }
                if inject_key(key, false, 1) == 1 {
                    Ok(())
                } else {
                    Err(Error::InputRejected)
                }
            });
            if let Err(error) = result {
                keyboard.get_or_insert(ReceiveFailure::Backend(error));
            } else {
                gate.keys.remove(index);
            }
        }
        let mut pointer = None;
        let mut native = NativeButtons {
            desktop: &desktop,
            motion: None,
        };
        if !gate.buttons.is_empty() {
            let cancel = desktop.ensure_active().and_then(|()| {
                cancel_pointer(
                    &gate.pointer_targets,
                    &gate.scope,
                    &mut gate.gesture,
                    gate.retiring_drag.as_mut(),
                    gate.is_desktop,
                )
            });
            if let Err(error) = cancel {
                pointer = Some(error);
            } else {
                gate.buttons.retain(|&button| {
                    if let Err(error) = native.insert(button, false) {
                        pointer.get_or_insert(error);
                        true
                    } else {
                        false
                    }
                });
                if !gate.buttons.contains(&Button::Left) {
                    gate.retiring_drag = None;
                }
            }
        }
        if keyboard.is_none() && pointer.is_none() {
            Ok(())
        } else {
            Err(CleanupError { keyboard, pointer })
        }
    }

    fn fail(&mut self, error: Error) -> ControlError {
        ControlError {
            cause: ControlFailure::Native(error),
            cleanup: self.release_all().err().map(Box::new),
        }
    }
    fn release_pointer(&mut self) -> Result<(), Error> {
        // Cancellation never becomes permission for a normal system drop.
        if self.buttons.is_empty() {
            self.system_drag.get_mut().take();
            self.retiring_drag = None;
            return Ok(());
        }
        self.desktop.ensure_active()?;
        if let Some(drag) = self.system_drag.get_mut().take() {
            self.retiring_drag = drag.retire();
        }
        let origins: Vec<_> = self
            .pointer_targets
            .iter()
            .map(|(_, target)| target.clone())
            .collect();
        let is_desktop = matches!(self.keyboard.backend().target, NativeTarget::Desktop { .. });
        cancel_pointer(
            &origins,
            &self.scope.borrow(),
            &mut self.gesture.borrow_mut(),
            self.retiring_drag.as_mut(),
            is_desktop,
        )?;
        let result = self.buttons.release_all(&mut NativeButtons {
            desktop: &self.desktop,
            motion: None,
        });
        self.pointer_targets
            .retain(|(button, _)| self.buttons.contains(*button));
        if !self.buttons.contains(Button::Left) {
            self.retiring_drag = None;
        }
        result
    }
    fn check_epoch(&self, epoch: u64) -> Result<(), ControlError> {
        let state = self.keyboard.state();
        if state.synchronized && state.epoch == epoch {
            Ok(())
        } else {
            Err(ControlError {
                cause: ControlFailure::Native(Error::StaleInput),
                cleanup: None,
            })
        }
    }
    fn ensure_pointer_target(&self, geometry: &WindowSnapshot) -> Result<(), Error> {
        match self
            .keyboard
            .backend()
            .ensure_target(&self.keyboard.state().pressed)
        {
            Ok(()) => Ok(()),
            Err(Error::NotForeground)
                if matches!(self.keyboard.backend().target, NativeTarget::Window(_)) =>
            {
                let target = self.keyboard.backend().find(geometry.id)?;
                // Explicitly scoped `WS_EX_NOACTIVATE` overlays (such as
                // non-focus-stealing approval cards) never become the Win32
                // foreground window; permit pointer clicks/motion/wheel while
                // keeping live `WindowFromPoint` and keyboard-foreground checks.
                // SAFETY: read-only extended style query on a strongly validated HWND.
                let ex_style = unsafe { GetWindowLongPtrW(target.hwnd(), GWL_EXSTYLE) } as u32;
                target.validate()?;
                if (ex_style & WS_EX_NOACTIVATE.0) != 0 {
                    Ok(())
                } else {
                    Err(Error::NotForeground)
                }
            }
            Err(error) => Err(error),
        }
    }

    fn pointer_geometry(&self, geometry: &WindowSnapshot) -> Result<WindowSnapshot, Error> {
        self.pointer_geometry_checked(geometry, false)
    }

    /// Validates live geometric/layout/foreground identity for idle pointer
    /// move and wheel input without rejecting on non-geometric WinEvents (such
    /// as window title, scrollbar, or tooltip state updates) that advance
    /// `input_revision`.
    fn wheel_geometry(&self, geometry: &WindowSnapshot) -> Result<WindowSnapshot, Error> {
        self.pointer_geometry_checked(geometry, true)
    }

    fn pointer_geometry_checked(
        &self,
        geometry: &WindowSnapshot,
        idle: bool,
    ) -> Result<WindowSnapshot, Error> {
        self.ensure_pointer_target(geometry)?;
        for button in Button::ALL {
            if !self.buttons.contains(button)
                // SAFETY: Fixed physical button VK; cleanup never enters this guard.
                && unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0
            {
                return Err(Error::ForeignInput(button.virtual_key()));
            }
        }
        let current = self
            .keyboard
            .backend()
            .find(geometry.id)?
            .snapshot_settled()?;
        self.keyboard
            .backend()
            .eligible_target(&current, &self.keyboard.state().pressed)?;
        check_move_geometry(geometry, &current, idle)?;
        Ok(current)
    }

    // None is an unsubmitted movement waiting for a geometry or capture
    // observation. Native input and its error handling follow this step.
    fn prepare_pointer_move(
        &self,
        epoch: u64,
        geometry: &WindowSnapshot,
        point: ClientPoint,
        wait_for_observation: bool,
        bounds: MotionBounds<'_>,
    ) -> Result<Option<PreparedMotion>, Error> {
        let Some(current) =
            observed_move_geometry(self.pointer_geometry(geometry), wait_for_observation)?
        else {
            return Ok(None);
        };
        if let MotionBounds::NativeMoveSize {
            location_frame: Some(frame),
            ..
        } = bounds
        {
            let from = frame.check_from(&current)?;
            let root = self.keyboard.backend().find(current.id)?;
            match root.only_location_events(from, current.input_revision) {
                Ok(true) => {}
                Ok(false) => return Err(Error::StaleGeometry),
                Err(Error::StateChanged) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        let requested = screen_point(&current, point)?;
        let destination = match self.pointer_route(epoch, &current, requested, true, bounds) {
            Ok(Some(destination)) => destination,
            Ok(None) => return Ok(None),
            Err(Error::StateChanged) if wait_for_observation => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(PreparedMotion {
            input: absolute_motion(destination.point)?,
            destination,
            window: current.id,
        }))
    }

    fn inject_pointer_motion(&mut self, prepared: PreparedMotion) -> Result<ScreenPoint, Error> {
        self.captured_control = None;
        inject_mouse(prepared.input)?;
        let MotionDestination {
            point,
            translation_revision,
            system_receiver,
            source_motion,
        } = prepared.destination;
        if let [(Button::Left, PointerTarget::Window(root, motion))] =
            self.pointer_targets.as_mut_slice()
            && root.id() == prepared.window
        {
            motion.submitted(translation_revision);
        }
        if let Some(drag) = self.system_drag.borrow_mut().as_mut() {
            drag.moved(prepared.window, point, system_receiver, source_motion);
        }
        Ok(ScreenPoint {
            x: point.x,
            y: point.y,
        })
    }

    fn check_press_display(
        &self,
        target: &WindowSnapshot,
        point: POINT,
        idle: bool,
    ) -> Result<(), Error> {
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
        let _dpi = DpiScope::new()?;
        // SAFETY: read-only lookup in physical coordinates, including monitor gaps.
        if !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }
            .0
            .is_null()
        {
            return Ok(());
        }
        if !idle || !target.window.contains(point.x, point.y) || target.id != self.target().id() {
            return Err(Error::OutsideTarget);
        }
        self.foreign_click_input(target)?;
        let modal = GUI_INMOVESIZE | GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
        if [gui_info(target.thread_id)?, gui_info(0)?]
            .iter()
            .any(|info| (info.flags & modal).0 != 0)
        {
            return Err(Error::OutsideTarget);
        }
        Err(Error::OffscreenPress)
    }

    fn foreign_click_input(&self, target: &WindowSnapshot) -> Result<(), Error> {
        // A new click carries no keyboard ownership. Even an ordinary foreign
        // key may be used by an application's drag gesture, so reject all held keys.
        for code in 8..=254 {
            // SAFETY: Fixed valid virtual-key range; this only reads physical state.
            if unsafe { GetAsyncKeyState(code) } < 0 {
                return Err(Error::ForeignInput(code as u16));
            }
        }
        for button in Button::ALL {
            // SAFETY: Physical button VK is fixed by the platform-independent enum.
            if unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0 {
                return Err(Error::ForeignInput(button.virtual_key()));
            }
        }
        // Thread zero inspects the foreground queue, which can differ from a
        // background click target's queue. Neither may own an existing capture.
        if !gui_info(0)?.hwndCapture.0.is_null()
            || !gui_info(target.thread_id)?.hwndCapture.0.is_null()
        {
            return Err(Error::OutsideTarget);
        }
        Ok(())
    }
    fn pointer_destination(&self, current: &WindowSnapshot, point: POINT) -> Result<(), Error> {
        self.pointer_route(
            0,
            current,
            point,
            false,
            MotionBounds::Held(HeldPointerBounds::Exact),
        )
        .map(|_| ())
    }
    fn pointer_route(
        &self,
        epoch: u64,
        current: &WindowSnapshot,
        point: POINT,
        allow_system: bool,
        bounds: MotionBounds<'_>,
    ) -> Result<Option<MotionDestination>, Error> {
        let _dpi = DpiScope::new()?;
        let source_gui = gui_info(current.thread_id)?;
        let captures = [source_gui.hwndCapture, gui_info(0)?.hwndCapture];
        let route = system_drag::capture_route_with_broker(
            captures,
            || {
                (allow_system && self.only_left_owned())
                    .then(|| {
                        self.system_drag
                            .borrow()
                            .as_ref()
                            .and_then(system_drag::Drag::detached_broker_capture)
                    })
                    .flatten()
            },
            |capture| self.keyboard.backend().contains_native(capture),
        )?;
        let handed_off = self
            .system_drag
            .borrow()
            .as_ref()
            .is_some_and(system_drag::Drag::handed_off);
        let ordinary = match bounds {
            MotionBounds::Held(bounds) => bounds,
            MotionBounds::NativeMoveSize {
                move_grip,
                location_frame,
            } => {
                if !handed_off
                    && route == system_drag::CaptureRoute::Scoped
                    && root_motion::captured(current.hwnd, &source_gui, captures)
                {
                    return Ok(Some(MotionDestination {
                        point: root_motion::reachable(point, current, move_grip)?,
                        translation_revision: move_grip.map(|_| current.input_revision),
                        system_receiver: false,
                        source_motion: None,
                    }));
                }
                if location_frame.is_some() {
                    return Err(Error::OutsideTarget);
                }
                HeldPointerBounds::Exact
            }
        };
        let point = routed_motion_point(
            route,
            handed_off,
            current.client,
            current.window,
            point,
            ordinary,
        )?;
        let destination = MotionDestination {
            point,
            translation_revision: None,
            system_receiver: matches!(route, system_drag::CaptureRoute::System(_)),
            source_motion: if allow_system
                && self.only_left_owned()
                && route == system_drag::CaptureRoute::Scoped
            {
                self.system_drag
                    .borrow()
                    .as_ref()
                    .and_then(|drag| drag.source_motion(current, point, captures))
            } else {
                None
            },
        };
        if let system_drag::CaptureRoute::System(capture) = route {
            if !allow_system || !self.only_left_owned() {
                return Err(Error::OutsideTarget);
            }
            return self
                .system_drag
                .borrow_mut()
                .as_mut()
                .ok_or(Error::OutsideTarget)?
                .route(epoch, current, capture, point)
                .map(|route| {
                    (route != system_drag::Route::AwaitingEvidence).then_some(destination)
                });
        }
        if !self.buttons.is_empty() && route == system_drag::CaptureRoute::Scoped {
            return Ok(Some(destination));
        }
        if !current.window.contains(point.x, point.y) {
            return Err(Error::OutsideTarget);
        }
        // SAFETY: Hit test of a value coordinate, without sending window messages.
        let hit = unsafe { WindowFromPoint(point) };
        if belongs(current.hwnd, hit) {
            Ok(Some(destination))
        } else {
            Err(Error::OutsideTarget)
        }
    }
    fn absolute_mouse(
        &self,
        current: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<MOUSEINPUT, Error> {
        let POINT { x, y } = screen_point(current, point)?;
        self.pointer_destination(current, POINT { x, y })?;
        absolute_motion(POINT { x, y })
    }

    fn only_left_owned(&self) -> bool {
        self.buttons.contains(Button::Left)
            && Button::ALL
                .into_iter()
                .all(|button| button == Button::Left || !self.buttons.contains(button))
    }

    fn check_button_up(
        &self,
        epoch: u64,
        button: Button,
        endpoint: Option<(WindowId, ScreenPoint)>,
        presented: impl FnOnce() -> Option<(WindowId, ScreenPoint)>,
    ) -> Result<(), Error> {
        let target = self
            .pointer_targets
            .iter()
            .find_map(|(owned, target)| {
                if *owned == button
                    && let PointerTarget::Window(target, _) = target
                {
                    return Some(target);
                }
                None
            })
            .ok_or(Error::StaleTarget)?;
        if let Some((window, expected)) = endpoint {
            if target.id() != window {
                return Err(Error::StaleTarget);
            }
            let current = target.snapshot()?;
            let _dpi = DpiScope::new()?;
            let mut cursor = POINT::default();
            // SAFETY: Observe the actual endpoint without moving the cursor.
            unsafe { GetCursorPos(&mut cursor) }
                .map_err(|e| Error::native("read ordered release point", e))?;
            // SAFETY: Value-only observations of routing on the controller's input desktop.
            let (foreground, hit, held) = unsafe {
                (
                    GetForegroundWindow(),
                    WindowFromPoint(cursor),
                    GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0,
                )
            };
            if cursor.x != expected.x
                || cursor.y != expected.y
                || !current.window.contains(cursor.x, cursor.y)
                || foreground != current.hwnd
                || !belongs(current.hwnd, hit)
                || !held
            {
                return Err(Error::OutsideTarget);
            }
        }
        let source = target.capture_for_cleanup()?.unwrap_or_default();
        let foreground = gui_info(0)?.hwndCapture;
        let route = system_drag::capture_route_with_broker(
            [source, foreground],
            || {
                (button == Button::Left && self.only_left_owned())
                    .then(|| {
                        self.system_drag
                            .borrow()
                            .as_ref()
                            .and_then(system_drag::Drag::detached_broker_capture)
                    })
                    .flatten()
            },
            |capture| {
                let member = self
                    .scope
                    .borrow()
                    .iter()
                    .find(|member| belongs(member.hwnd(), capture))
                    .cloned();
                if let Some(member) = member {
                    member.validate_cleanup_identity()?;
                    if endpoint.is_some() && !belongs(target.hwnd(), capture) {
                        return Err(Error::OutsideTarget);
                    }
                    Ok(true)
                } else if endpoint.is_none()
                    && button == Button::Left
                    && self.only_left_owned()
                    && self.keyboard.state().synchronized
                    && let Ok(current) = target.snapshot()
                    && matches!(
                        self.classify_thread_drag(None, &current, false)?,
                        Some(
                            ThreadDragOwner::SiblingActive(sibling)
                                | ThreadDragOwner::SiblingPending(sibling)
                        ) if belongs(sibling, capture)
                    )
                {
                    let _dpi = DpiScope::new()?;
                    let cursor = self.held_drag_cursor()?;
                    if self
                        .system_drag
                        .borrow()
                        .as_ref()
                        .is_some_and(|drag| drag.last_point() != cursor)
                    {
                        return Err(Error::StaleGeometry);
                    }
                    Ok(true)
                } else if endpoint.is_none()
                    && button == Button::Left
                    && self.only_left_owned()
                    && self.keyboard.state().synchronized
                    && matches!(target.validate(), Err(Error::Closed | Error::StaleTarget))
                    && target.owns_cleanup_thread_capture(capture)?
                {
                    Ok(true)
                } else {
                    Ok(false)
                }
            },
        )?;
        let handed_off = self
            .system_drag
            .borrow()
            .as_ref()
            .is_some_and(system_drag::Drag::handed_off);
        if !handed_off && !matches!(route, system_drag::CaptureRoute::System(_)) {
            // Preserve ordinary owned release, including native root capture
            // outside the client and a capture which has already ended.
            return Ok(());
        }
        if button != Button::Left || !self.only_left_owned() {
            return Err(Error::OutsideTarget);
        }
        let current = target.snapshot()?;
        self.keyboard
            .backend()
            .ensure_target(&self.keyboard.state().pressed)?;
        self.keyboard
            .backend()
            .eligible_target(&current, &self.keyboard.state().pressed)?;
        let _dpi = DpiScope::new()?;
        let mut cursor = POINT::default();
        // SAFETY: Read-only physical position; UP never replays a missing MOVE.
        unsafe { GetCursorPos(&mut cursor) }
            .map_err(|e| Error::native("read system drag release point", e))?;
        let mut drag = self.system_drag.borrow_mut();
        let drag = drag.as_mut().ok_or(Error::OutsideTarget)?;
        match route {
            system_drag::CaptureRoute::System(capture) => {
                drag.release(epoch, &current, capture, cursor, || {
                    endpoint.or_else(presented)
                })
            }
            system_drag::CaptureRoute::None | system_drag::CaptureRoute::Scoped => {
                drag.complete(epoch, &current, cursor)
            }
        }
    }
}

fn routed_motion_point(
    route: system_drag::CaptureRoute,
    handed_off: bool,
    client: crate::Rect,
    window: crate::Rect,
    requested: POINT,
    bounds: HeldPointerBounds,
) -> Result<POINT, Error> {
    if matches!(route, system_drag::CaptureRoute::System(_)) {
        // Check the original intent before any clamping or receiver binding.
        // The system route also checks actual cursor, foreground and hit scope.
        return client
            .contains(requested.x, requested.y)
            .then_some(requested)
            .ok_or(Error::OutsideTarget);
    }
    if handed_off {
        // Completed handoffs have a separate owned-UP path; a changed capture
        // must never downgrade a pending system MOVE to ordinary clamping.
        return Err(Error::OutsideTarget);
    }
    match bounds {
        HeldPointerBounds::Exact => Ok(requested),
        HeldPointerBounds::OrdinaryClient => {
            if client.right <= client.left || client.bottom <= client.top {
                return Err(Error::OutsideTarget);
            }
            Ok(POINT {
                x: requested.x.clamp(client.left, client.right - 1),
                y: requested.y.clamp(client.top, client.bottom - 1),
            })
        }
        HeldPointerBounds::OrdinaryWindow => {
            if window.right <= window.left || window.bottom <= window.top {
                return Err(Error::OutsideTarget);
            }
            Ok(POINT {
                x: requested.x.clamp(window.left, window.right - 1),
                y: requested.y.clamp(window.top, window.bottom - 1),
            })
        }
    }
}

fn absolute_motion(POINT { x, y }: POINT) -> Result<MOUSEINPUT, Error> {
    let _dpi = DpiScope::new()?;
    // SAFETY: Value-only metrics queried under physical-pixel awareness.
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    Ok(MOUSEINPUT {
        dx: normalize(x, left, width)?,
        dy: normalize(y, top, height)?,
        dwFlags: MOUSEEVENTF_MOVE
            | MOUSEEVENTF_ABSOLUTE
            | MOUSEEVENTF_VIRTUALDESK
            | MOUSEEVENTF_MOVE_NOCOALESCE,
        ..Default::default()
    })
}

impl Drop for InputController {
    fn drop(&mut self) {
        let _ = self.release_all();
        // A desktop change can stop release_all before it retires the press.
        // Transfer an already-bound receiver without observing the new desktop.
        let retiring_drag = self.retiring_drag.take().or_else(|| {
            self.system_drag
                .get_mut()
                .take()
                .and_then(system_drag::Drag::into_bound_cleanup)
        });
        let mut registry = gates().lock().unwrap_or_else(|p| p.into_inner());
        let gate = Gate {
            active: false,
            is_desktop: matches!(self.keyboard.backend().target, NativeTarget::Desktop { .. }),
            keys: self.keyboard.state().pressed,
            buttons: Button::ALL
                .into_iter()
                .filter(|&b| self.buttons.contains(b))
                .collect(),
            pointer_targets: self
                .pointer_targets
                .iter()
                .map(|(_, target)| target.clone())
                .collect(),
            scope: self.scope.borrow().clone(),
            gesture: std::mem::take(self.gesture.get_mut()),
            retiring_drag,
        };
        if gate.clean() {
            registry.remove(&self.desktop);
        } else {
            registry.insert(self.desktop.clone(), gate);
        }
    }
}

fn cancel_pointer(
    origins: &[PointerTarget],
    scope: &[TrackedWindow],
    gesture: &mut DesktopGesture,
    mut retiring_drag: Option<&mut system_drag::RetiringDrag>,
    is_desktop: bool,
) -> Result<(), Error> {
    if origins.is_empty() {
        // Desktop clicks on protected Shell/elevated surfaces (Start Menu,
        // Action Center, Task Manager) intentionally leave `pointer_targets`
        // empty because `try_observe_down_origin` cannot mark them. Allow
        // releasing the owned physical button UP instead of wedging quarantine.
        return if is_desktop {
            Ok(())
        } else {
            Err(Error::StaleTarget)
        };
    }
    if let Some(drag) = retiring_drag.as_deref_mut() {
        drag.ensure_idle()?;
    }
    if matches!(origins[0], PointerTarget::Desktop(_)) {
        let origins = origins
            .iter()
            .map(|origin| match origin {
                PointerTarget::Desktop(origin) => origin.clone(),
                PointerTarget::Window(..) => unreachable!("one controller has one input grant"),
            })
            .collect::<Vec<_>>();
        gesture.cancel(&origins)?;
        return if gui_info(0)?.hwndCapture.0.is_null() {
            Ok(())
        } else {
            Err(Error::CleanupPending)
        };
    }
    // A real menu may have taken capture from the window that accepted DOWN.
    // Cancel only a strongly retained, explicitly authorized capture owner. This
    // also works after the observer stops, using cleanup-only identity checks.
    let mut cancelled = Vec::new();
    for target in scope {
        if let Some(capture) = target.capture_for_cleanup()? {
            let owner =
                if let Some(member) = scope.iter().find(|member| belongs(member.hwnd(), capture)) {
                    // An exited process's old HWND may now name somebody else's capture.
                    // Require a still-live strong identity before authorizing direct member cancel.
                    member.validate_cleanup_identity()?;
                    member
                } else {
                    let mut sibling_owner = None;
                    for member in scope {
                        if member.owns_cleanup_thread_capture(capture)? {
                            sibling_owner = Some(member);
                            break;
                        }
                    }
                    sibling_owner.ok_or(Error::InvalidTarget(
                        "native capture is outside the input scope",
                    ))?
                };
            owner.cancel_capture()?;
            cancelled.push(owner.id());
        }
    }
    // Without current capture, the DOWN may still be in the native queue. Keep
    // the existing bounded WM_CANCELMODE precaution for each actual DOWN target.
    for target in origins {
        let PointerTarget::Window(target, _) = target else {
            unreachable!("one controller has one input grant")
        };
        if !cancelled.contains(&target.id()) {
            target.cancel_capture()?;
            cancelled.push(target.id());
        }
    }
    // Cancellation can destroy a target or hand capture to another window. Do
    // not turn a closed-origin no-op into permission to send UP into new capture.
    for target in scope {
        if target.capture_for_cleanup()?.is_some() {
            return Err(Error::CleanupPending);
        }
    }
    if !gui_info(0)?.hwndCapture.0.is_null() {
        return Err(Error::CleanupPending);
    }
    if let Some(drag) = retiring_drag {
        drag.ensure_idle()?;
    }
    Ok(())
}

enum NativeTarget {
    Window(TrackedWindow),
    Desktop {
        display: TrackedDisplay,
        windows: Arc<crate::window::Shared>,
    },
}

#[derive(Clone, Copy)]
enum ClickTarget {
    Window(WindowId),
    Desktop,
}

struct NativeKeyboard {
    target: NativeTarget,
    scope: Rc<RefCell<Vec<TrackedWindow>>>,
    desktop: Desktop,
    click_reset: Rc<Cell<Option<ClickTarget>>>,
    sibling_drag_thread: Rc<Cell<Option<u32>>>,
    // Desktop mode has no fixed APP root. Retain the observed foreground
    // lifetime through native insertion, without accumulating every past window.
    foreground: RefCell<Option<TrackedWindow>>,
}
impl NativeKeyboard {
    fn desktop_target(&self, hwnd: HWND) -> Result<TrackedWindow, Error> {
        let NativeTarget::Desktop { display, windows } = &self.target else {
            return Err(Error::InvalidTarget("controller does not own the desktop"));
        };
        display.validate()?;
        self.workspace_target(windows, hwnd)
    }

    fn workspace_target(
        &self,
        windows: &Arc<crate::window::Shared>,
        hwnd: HWND,
    ) -> Result<TrackedWindow, Error> {
        windows.check()?;
        if windows.input_desktop != self.desktop {
            return Err(Error::WrongDesktop);
        }
        if hwnd.0.is_null() {
            return Err(Error::NotForeground);
        }
        // SAFETY: Read-only root query; track_shared verifies desktop and lifetime.
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        WindowTracker::track_shared(windows, root)
    }

    fn find(&self, id: WindowId) -> Result<TrackedWindow, Error> {
        self.scope
            .borrow()
            .iter()
            .find(|target| target.id() == id)
            .cloned()
            .ok_or(Error::InvalidTarget(
                "window is outside the explicit input scope",
            ))
    }

    /// Resolves a hidden/unlisted foreground owner for an active standalone menu
    /// or popup already in `self.scope` (e.g. a notification-area `TrackPopupMenu`
    /// `#32768` or Qt5 `QMenu` whose foreground/capture resides on the app's hidden
    /// tray message window on the same GUI thread).
    fn active_menu_owner(&self) -> Option<(TrackedWindow, HWND)> {
        if matches!(self.target, NativeTarget::Desktop { .. }) {
            return None;
        }
        // SAFETY: Read-only native foreground query on the current input desktop.
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.0.is_null() {
            return None;
        }
        for target in self.scope.borrow().iter() {
            let Ok(snapshot) = target.snapshot() else {
                continue;
            };
            if !snapshot.visible || !snapshot.enabled || snapshot.minimized {
                continue;
            }
            let Ok(info) = gui_info(snapshot.thread_id) else {
                continue;
            };
            let is_menu_owner = info.flags.contains(GUI_INMENUMODE)
                && !info.hwndMenuOwner.0.is_null()
                && belongs(foreground, info.hwndMenuOwner);
            let is_popup_owner = snapshot.owner == Some(foreground)
                && (info.hwndActive == foreground || info.hwndCapture == foreground);
            // SAFETY: read-only thread & visibility check on the live foreground HWND.
            let same_thread_hidden_owner = unsafe {
                GetWindowThreadProcessId(foreground, None) == snapshot.thread_id
                    && !IsWindowVisible(foreground).as_bool()
            } && (info.hwndActive == foreground
                || info.hwndCapture == foreground);
            if is_menu_owner || is_popup_owner || same_thread_hidden_owner {
                return Some((target.clone(), foreground));
            }
        }
        None
    }

    fn contains_native(&self, hwnd: HWND) -> Result<bool, Error> {
        if hwnd.0.is_null() {
            return Ok(false);
        }
        if matches!(self.target, NativeTarget::Desktop { .. }) {
            self.desktop_target(hwnd)?;
            return Ok(true);
        }
        for target in self.scope.borrow().iter() {
            if belongs(target.hwnd(), hwnd) {
                target.validate()?;
                return Ok(true);
            }
        }
        if let Some((target, owner_hwnd)) = self.active_menu_owner()
            && belongs(owner_hwnd, hwnd)
        {
            target.validate()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn destination(&self) -> Result<WindowSnapshot, Error> {
        if let Some(ClickTarget::Window(id)) = self.click_reset.get() {
            return self.find(id)?.snapshot();
        }
        // SAFETY: Read-only native foreground query. Authorization is checked
        // against explicit strong identities, never PID or inferred ownership.
        let foreground = unsafe { GetForegroundWindow() };
        if matches!(self.target, NativeTarget::Desktop { .. }) {
            let target = self.desktop_target(foreground)?;
            let snapshot = target.snapshot()?;
            let info = gui_info(snapshot.thread_id)?;
            if !snapshot.foreground
                || (!belongs(snapshot.hwnd, info.hwndFocus)
                    && !desktop_menu_owner(&snapshot, &info))
            {
                return Err(Error::NotForeground);
            }
            *self.foreground.borrow_mut() = Some(target);
            return Ok(snapshot);
        }
        if let Some(target) = self
            .scope
            .borrow()
            .iter()
            .find(|target| target.hwnd() == foreground)
            .cloned()
        {
            let snapshot = target.snapshot()?;
            let info = gui_info(snapshot.thread_id)?;
            let global_focus_in_root = gui_info(0).ok().map(|g| g.hwndFocus).is_some_and(|focus| {
                !focus.0.is_null()
                        // SAFETY: Read-only root ancestor query on live focused child HWND.
                        && unsafe { GetAncestor(focus, GA_ROOT) } == snapshot.hwnd
            });
            let focus_ok = self.contains_native(info.hwndFocus)?
                || global_focus_in_root
                || (info.hwndFocus.0.is_null()
                    && (info.flags.contains(GUI_INMENUMODE) || info.hwndActive == snapshot.hwnd));
            if !snapshot.foreground || !focus_ok {
                return Err(Error::NotForeground);
            }
            return Ok(snapshot);
        }
        if let Some((target, _)) = self.active_menu_owner() {
            return target.snapshot();
        }
        Err(Error::NotForeground)
    }

    fn eligible_target(&self, target: &WindowSnapshot, owned: &[KeyIdentity]) -> Result<(), Error> {
        self.desktop.ensure_active()?;
        // Native menu loops can use a hidden/minimized foreground owner.
        // Only a whole-desktop grant accepts that native routing state;
        // APP-scoped input keeps its visible/enabled target requirement.
        if (!target.visible || !target.enabled || target.minimized)
            && (!matches!(self.target, NativeTarget::Desktop { .. })
                || !desktop_menu_owner(target, &gui_info(target.thread_id)?))
        {
            return Err(Error::NotForeground);
        }
        self.check_foreign_modifiers(target.thread_id, owned)
    }

    fn desktop_keyboard_thread(&self) -> u32 {
        if let Ok(info) = gui_info(0) {
            let focus_or_active = if !info.hwndFocus.0.is_null() {
                info.hwndFocus
            } else {
                info.hwndActive
            };
            if !focus_or_active.0.is_null() {
                // SAFETY: Read-only thread lookup for the live foreground focus HWND.
                let tid = unsafe { GetWindowThreadProcessId(focus_or_active, None) };
                if tid != 0 {
                    return tid;
                }
            }
        }
        // SAFETY: Read-only native foreground query.
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            // SAFETY: Read-only thread lookup for the live foreground HWND.
            let tid = unsafe { GetWindowThreadProcessId(fg, None) };
            if tid != 0 {
                return tid;
            }
        }
        0
    }

    fn check_foreign_modifiers(&self, thread: u32, owned: &[KeyIdentity]) -> Result<(), Error> {
        let layout = thread_keyboard_layout(thread);
        let codes = owned
            .iter()
            .map(|&key| map_key(key, layout))
            .collect::<Result<Vec<_>, _>>()?;
        for code in [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0x5b, 0x5c] {
            if !codes.contains(&code) && self.is_down(code)? {
                return Err(Error::ForeignInput(code));
            }
        }
        Ok(())
    }
}
struct ClickReset(Rc<Cell<Option<ClickTarget>>>);
impl ClickReset {
    fn new(context: Rc<Cell<Option<ClickTarget>>>, target: ClickTarget) -> Self {
        context.set(Some(target));
        Self(context)
    }
}
impl Drop for ClickReset {
    fn drop(&mut self) {
        self.0.set(None);
    }
}
struct SiblingDragKeyboard(Rc<Cell<Option<u32>>>);
impl SiblingDragKeyboard {
    fn new(context: Rc<Cell<Option<u32>>>, thread_id: u32) -> Self {
        context.set(Some(thread_id));
        Self(context)
    }
}
impl Drop for SiblingDragKeyboard {
    fn drop(&mut self) {
        self.0.set(None);
    }
}
impl KeyboardBackend for NativeKeyboard {
    type Error = Error;
    fn ensure_target(&self, owned: &[KeyIdentity]) -> Result<(), Error> {
        if let Some(ClickTarget::Desktop) = self.click_reset.get() {
            self.desktop.ensure_active()?;
            let NativeTarget::Desktop { display, windows } = &self.target else {
                return Err(Error::InvalidTarget("desktop reset on a window controller"));
            };
            windows.check()?;
            return display.validate();
        }
        if let Some(thread_id) = self.sibling_drag_thread.get() {
            self.desktop.ensure_active()?;
            return self.check_foreign_modifiers(thread_id, owned);
        }
        if let NativeTarget::Desktop { display, windows } = &self.target {
            // Desktop mode authorizes keyboard input to the entire active
            // unlocked Default desktop without per-HWND SetPropW or root-thread
            // hwndFocus restrictions (so XAML Islands, UWP CoreWindow, Start
            // Menu, Search, Terminal, Notepad, and elevated apps all work).
            self.desktop.ensure_active()?;
            windows.check()?;
            display.validate()?;
            return self.check_foreign_modifiers(self.desktop_keyboard_thread(), owned);
        }
        self.eligible_target(&self.destination()?, owned)
    }
    fn ensure_release(&self) -> Result<(), Error> {
        self.desktop.ensure_active()
    }
    fn ensure_owned_up(&self, owned: &[KeyIdentity]) -> Result<(), Error> {
        match self.target {
            NativeTarget::Desktop { .. } => self.ensure_release(),
            NativeTarget::Window(_) => self.ensure_target(owned),
        }
    }
    fn key_code(&self, key: KeyIdentity) -> Result<u16, Error> {
        if let Some(thread_id) = self.sibling_drag_thread.get() {
            return map_key(key, thread_keyboard_layout(thread_id));
        }
        if matches!(self.target, NativeTarget::Desktop { .. }) {
            return map_key(key, thread_keyboard_layout(self.desktop_keyboard_thread()));
        }
        let target = self.destination()?;
        map_key(key, thread_keyboard_layout(target.thread_id))
    }
    fn is_down(&self, key_code: u16) -> Result<bool, Error> {
        // SAFETY: Key code is validated by the receiver; no pointers are used.
        Ok(unsafe { GetAsyncKeyState(i32::from(key_code)) } < 0)
    }
    fn insert(&mut self, key: KeyIdentity, down: bool, repeat_count: u16) -> Result<u16, Error> {
        Ok(inject_key(key, down, repeat_count))
    }
    fn mask_modifier_release(&mut self) -> Result<(), Error> {
        let _ = inject_menu_mask();
        Ok(())
    }
}

struct NativeButtons<'a> {
    desktop: &'a Desktop,
    motion: Option<MOUSEINPUT>,
}
impl ButtonBackend for NativeButtons<'_> {
    type Error = Error;
    fn insert(&mut self, button: Button, down: bool) -> Result<(), Error> {
        self.desktop.ensure_active()?;
        // SAFETY: Physical button VK is a fixed valid Windows key code.
        if down && unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0 {
            return Err(Error::ForeignInput(button.virtual_key()));
        }
        let (flags, data) = button.win32_flags(down);
        let motion = self.motion.unwrap_or_default();
        inject_mouse(MOUSEINPUT {
            dwFlags: motion.dwFlags | MOUSE_EVENT_FLAGS(flags),
            mouseData: data,
            ..motion
        })
    }
}

fn keyboard_input(key: KeyIdentity, down: bool) -> INPUT {
    let mut flags = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    if key.scan_code != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    // SendInput silently drops Set-1 Right Shift (0x36) when KEYEVENTF_EXTENDEDKEY is set.
    if key.extended && key.scan_code != 0x36 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(if key.scan_code == 0 {
                    key.virtual_key
                } else {
                    0
                }),
                wScan: key.scan_code,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// Unassigned Win32 virtual key (standard Menu Mask Key) injected before
/// interrupted `Alt`/`Win` releases so foreground apps receive a clean UP
/// without triggering solo-Alt menu/Ribbon KeyTips or the remote Start Menu.
const MENU_MASK_VK: u16 = 0xE8;

fn inject_menu_mask() -> u16 {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(MENU_MASK_VK),
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(MENU_MASK_VK),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    // SAFETY: two initialized contiguous INPUT values with exact ABI size.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as u16 }
}

fn inject_key(key: KeyIdentity, down: bool, count: u16) -> u16 {
    let input = keyboard_input(key, down);
    let inputs = vec![input; usize::from(count)];
    // SAFETY: Initialized contiguous INPUT values, exact ABI size, bounded u16 count.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as u16 }
}
fn inject_mouse(mouse: MOUSEINPUT) -> Result<(), Error> {
    submit_mouse(mouse, |input| {
        // SAFETY: One initialized INPUT and its exact native structure size.
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }
    })
}

fn submit_mouse(mouse: MOUSEINPUT, send: impl FnOnce(INPUT) -> u32) -> Result<(), Error> {
    // Windows also uses the submitting thread's DPI context when mapping
    // absolute input onto the virtual desktop. Keep it through SendInput.
    let _dpi = mouse
        .dwFlags
        .contains(MOUSEEVENTF_ABSOLUTE)
        .then(DpiScope::new)
        .transpose()?;
    if send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: mouse },
    }) == 1
    {
        Ok(())
    } else {
        Err(Error::InputRejected)
    }
}
fn thread_keyboard_layout(thread: u32) -> HKL {
    // SAFETY: Read-only layout query; falls back to the foreground queue layout (0)
    // when a ConsoleWindowClass target reports a non-GUI console client thread.
    let layout = unsafe { GetKeyboardLayout(thread) };
    if layout.0.is_null() && thread != 0 {
        // SAFETY: Read-only fallback query for the foreground queue's keyboard layout.
        unsafe { GetKeyboardLayout(0) }
    } else {
        layout
    }
}

fn live_os_thread(thread: u32) -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, WAIT_TIMEOUT},
        System::Threading::{
            OpenThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SYNCHRONIZE, WaitForSingleObject,
        },
    };
    if thread == 0 {
        return false;
    }
    // SAFETY: Query/wait-only thread handle closed immediately after 0ms state check.
    let Ok(handle) = (unsafe {
        OpenThread(
            THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE,
            false,
            thread,
        )
    }) else {
        return false;
    };
    // SAFETY: `handle` is a valid thread handle opened with SYNCHRONIZE above.
    let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    // SAFETY: Closes the thread handle opened in this function exactly once.
    let _ = unsafe { CloseHandle(handle) };
    alive
}

fn foreground_gui_belongs_to_thread(fg: &GUITHREADINFO, thread: u32) -> bool {
    // SAFETY: Read-only window thread queries on candidate handles.
    let fg_hwnd = unsafe { GetForegroundWindow() };
    [
        fg.hwndActive,
        fg.hwndFocus,
        fg.hwndCapture,
        fg.hwndMoveSize,
        fg.hwndMenuOwner,
        fg_hwnd,
    ]
    .into_iter()
    .any(|h| {
        if h.0.is_null() {
            return false;
        }
        // SAFETY: Read-only Win32 thread query on a non-null candidate HWND.
        let owner_tid = unsafe { GetWindowThreadProcessId(h, None) };
        owner_tid == thread
    })
}

pub(crate) fn raw_gui_info(thread: u32) -> windows::core::Result<GUITHREADINFO> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Correctly sized native output structure remains live for the call.
    match unsafe { GetGUIThreadInfo(thread, &mut info) } {
        Ok(()) => Ok(info),
        Err(err)
            if thread != 0
                && err.code()
                    == windows::core::HRESULT::from_win32(
                        windows::Win32::Foundation::ERROR_INVALID_PARAMETER.0,
                    )
                && live_os_thread(thread) =>
        {
            let mut fg = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: Thread 0 queries the active desktop's foreground GUI queue,
            // which conhost.exe owns for ConsoleWindowClass windows whose reported
            // GetWindowThreadProcessId names the non-GUI console client thread.
            if unsafe { GetGUIThreadInfo(0, &mut fg) }.is_ok()
                && foreground_gui_belongs_to_thread(&fg, thread)
            {
                Ok(fg)
            } else {
                Ok(info)
            }
        }
        Err(err) => Err(err),
    }
}

fn gui_info(thread: u32) -> Result<GUITHREADINFO, Error> {
    raw_gui_info(thread).map_err(|e| Error::native("GetGUIThreadInfo", e))
}
fn belongs(parent: HWND, window: HWND) -> bool {
    // SAFETY: Native identity query only; invalid handles simply fail the check.
    window == parent || unsafe { IsChild(parent, window).as_bool() }
}

/// True when a window's outer rectangle shifted as a genuine translation (both
/// opposite edges of at least one axis moved in the same direction, or the
/// top-left returned to the exact starting point after translating) while width
/// and height changed by at most minor DPI/frame rounding (`<= 16px`).
/// Anchored single-edge or corner resizes (even 1px) always return `false`.
fn is_dpi_rounded_translation(before: crate::Rect, after: crate::Rect) -> bool {
    const MAX_ROUNDING_DELTA: u32 = 16;
    let dl = i64::from(after.left) - i64::from(before.left);
    let dr = i64::from(after.right) - i64::from(before.right);
    let dt = i64::from(after.top) - i64::from(before.top);
    let db = i64::from(after.bottom) - i64::from(before.bottom);
    let x_shifted = (dl > 0 && dr > 0) || (dl < 0 && dr < 0);
    let y_shifted = (dt > 0 && db > 0) || (dt < 0 && db < 0);
    let returned_to_origin = dl == 0 && dt == 0;
    (x_shifted || y_shifted || returned_to_origin)
        && after.width().abs_diff(before.width()) <= MAX_ROUNDING_DELTA
        && after.height().abs_diff(before.height()) <= MAX_ROUNDING_DELTA
}
fn desktop_menu_owner(target: &WindowSnapshot, info: &GUITHREADINFO) -> bool {
    target.foreground
        && info.flags.contains(GUI_INMENUMODE)
        && !info.hwndMenuOwner.0.is_null()
        && belongs(target.hwnd, info.hwndMenuOwner)
}
// Used only for the window geometry read, before checking the capture
// recipient or submitting native input. Errors from those later stages must
// never be converted into permission to replay a movement.
fn observed_move_geometry<T>(
    sample: Result<T, Error>,
    wait_for_observation: bool,
) -> Result<Option<T>, Error> {
    match sample {
        Err(Error::StateChanged | Error::StaleGeometry) if wait_for_observation => Ok(None),
        other => other.map(Some),
    }
}

fn submit_held_move<T, R>(
    prepared: Result<Option<T>, Error>,
    inject: impl FnOnce(T) -> Result<R, Error>,
) -> Result<Option<R>, Error> {
    prepared?.map(inject).transpose()
}

fn check_move_geometry(
    geometry: &WindowSnapshot,
    current: &WindowSnapshot,
    idle: bool,
) -> Result<(), Error> {
    if idle {
        check_wheel_geometry(geometry, current)
    } else {
        check_geometry(geometry, current)
    }
}

fn check_geometry(geometry: &WindowSnapshot, current: &WindowSnapshot) -> Result<(), Error> {
    if geometry.id != current.id
        || geometry.input_revision != current.input_revision
        || geometry.position_revision != current.position_revision
        || !geometry.layout_matches(current)
        || geometry.client != current.client
    {
        Err(Error::StaleGeometry)
    } else {
        Ok(())
    }
}

fn check_wheel_geometry(geometry: &WindowSnapshot, current: &WindowSnapshot) -> Result<(), Error> {
    if geometry.id != current.id
        || geometry.position_revision != current.position_revision
        || !geometry.layout_matches(current)
        || geometry.client != current.client
    {
        Err(Error::StaleGeometry)
    } else {
        Ok(())
    }
}
fn screen_point(current: &WindowSnapshot, point: ClientPoint) -> Result<POINT, Error> {
    Ok(POINT {
        x: i32::try_from(i64::from(current.client.left) + i64::from(point.x))
            .map_err(|_| Error::OutsideTarget)?,
        y: i32::try_from(i64::from(current.client.top) + i64::from(point.y))
            .map_err(|_| Error::OutsideTarget)?,
    })
}
fn map_key(key: KeyIdentity, layout: HKL) -> Result<u16, Error> {
    if key.scan_code == 0 {
        return Ok(key.virtual_key);
    }

    // Set-1 Right Shift (0x36) and NumLock (0x45) are non-E0 in Windows'
    // MAPVK_VSC_TO_VK_EX table (0xE036 and 0xE045 both return 0), even though
    // WM_KEYDOWN/WM_KEYUP commonly sets KF_EXTENDED on both keys.
    let vsc = u32::from(key.scan_code)
        | if key.extended && !matches!(key.scan_code, 0x36 | 0x45) {
            0xe000
        } else {
            0
        };

    // SAFETY: This API returns a value mapping, without modifying keyboard state.
    let code = unsafe { MapVirtualKeyExW(vsc, MAPVK_VSC_TO_VK_EX, Some(layout)) };
    u16::try_from(code)
        .ok()
        .filter(|&c| c != 0 && c <= 0xfe)
        .ok_or(Error::InvalidTarget("unmapped scan code"))
}
pub(crate) struct DpiScope(DPI_AWARENESS_CONTEXT);
impl DpiScope {
    pub(crate) fn new() -> Result<Self, Error> {
        // SAFETY: Scoped change to the calling thread, restored by Drop.
        let old =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if old.0.is_null() {
            Err(Error::native(
                "SetThreadDpiAwarenessContext",
                windows::core::Error::from_thread(),
            ))
        } else {
            Ok(Self(old))
        }
    }
}
impl Drop for DpiScope {
    fn drop(&mut self) {
        // SAFETY: Restore the valid thread-local context returned on entry.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}
fn normalize(value: i32, origin: i32, extent: i32) -> Result<i32, Error> {
    let offset = i64::from(value) - i64::from(origin);
    if extent <= 0 || offset < 0 || offset >= i64::from(extent) {
        return Err(Error::OutsideTarget);
    }
    if extent > 65536 {
        return Err(Error::InvalidTarget(
            "virtual desktop exceeds absolute input precision",
        ));
    }
    // Windows maps 65536 discrete input coordinates into screen pixel buckets.
    // Interpolating between endpoints with 65535/(extent-1) can hit the previous
    // pixel. Select the center of the integer bucket for this exact pixel.
    let extent = i64::from(extent);
    let start = (offset * 65536 + extent - 1) / extent;
    let end = ((offset + 1) * 65536 + extent - 1) / extent;
    Ok(((start + end - 1) / 2) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_mouse_submission_uses_physical_pixels_and_restores_the_callers_context() {
        use windows::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_UNAWARE,
            GetThreadDpiAwarenessContext,
        };
        // SAFETY: Change only the test thread and restore it even on unwind.
        let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE) };
        assert!(!previous.0.is_null());
        let _restore = DpiScope(previous);
        let current_is = |context| {
            // SAFETY: Compare the calling thread's context with a predefined context.
            unsafe {
                AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), context).as_bool()
            }
        };
        for flags in [
            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE | MOUSEEVENTF_VIRTUALDESK,
            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE | MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP,
        ] {
            for count in [1, 0] {
                let result = submit_mouse(
                    MOUSEINPUT {
                        dwFlags: flags,
                        ..Default::default()
                    },
                    |_| {
                        assert!(current_is(if flags.contains(MOUSEEVENTF_ABSOLUTE) {
                            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
                        } else {
                            DPI_AWARENESS_CONTEXT_UNAWARE
                        }));
                        count
                    },
                );
                assert_eq!(result.is_ok(), count == 1);
                assert!(current_is(DPI_AWARENESS_CONTEXT_UNAWARE));
            }
        }
    }

    #[test]
    fn anchored_edge_resize_distinguishes_dpi_rounded_translation_from_border_resize() {
        let orig = crate::Rect {
            left: 331,
            top: 80,
            right: 2011,
            bottom: 1088,
        };
        // High-DPI window drag moving (+16, +3) while rounding width/height by +2px.
        let moved_rounded = crate::Rect {
            left: 347,
            top: 83,
            right: 2029,
            bottom: 1093,
        };
        assert!(is_dpi_rounded_translation(orig, moved_rounded));
        // Dragging back to the exact starting top-left with +2px width / +8px height drift.
        let returned_rounded = crate::Rect {
            left: 331,
            top: 80,
            right: 2013,
            bottom: 1096,
        };
        assert!(is_dpi_rounded_translation(orig, returned_rounded));
        // Genuine HTLEFT border resize (even 1px or 100px: right edge stationary).
        let left_resize = crate::Rect {
            left: 431,
            top: 80,
            right: 2011,
            bottom: 1088,
        };
        assert!(!is_dpi_rounded_translation(orig, left_resize));
        let small_left_resize = crate::Rect {
            left: 330,
            top: 80,
            right: 2011,
            bottom: 1088,
        };
        assert!(!is_dpi_rounded_translation(orig, small_left_resize));
        // Genuine HTTOP border resize (bottom edge stationary).
        let top_resize = crate::Rect {
            left: 331,
            top: 130,
            right: 2011,
            bottom: 1088,
        };
        assert!(!is_dpi_rounded_translation(orig, top_resize));
    }

    #[test]
    fn returned_frame_and_last_submitted_move_must_share_the_observed_interval() {
        let first = TranslationHistory::submitted(None, 2200);
        assert_eq!(first.check_from(2213, 2263).unwrap(), 2200);
        let later = TranslationHistory::submitted(Some(first), 2258);
        assert_eq!(later.check_from(2213, 2263).unwrap(), 2213);
        assert!(later.check_from(2199, 2263).is_err());
        assert!(later.check_from(2213, 2257).is_err());
        let new_press = TranslationHistory::submitted(None, 2264);
        assert!(new_press.check_from(2213, 2265).is_err());
    }
    #[test]
    fn absolute_coordinates_land_in_the_requested_signed_screen_pixel() {
        for extent in [1, 1920, 3840, 50000, 65536] {
            for offset in 0..extent {
                let normalized = normalize(offset - 1920, -1920, extent).unwrap();
                assert!((0..65536).contains(&normalized));
                assert_eq!(
                    i64::from(normalized) * i64::from(extent) / 65536,
                    i64::from(offset)
                );
            }
        }
        assert!(normalize(1920, -1920, 3840).is_err());
        assert!(normalize(-1921, -1920, 3840).is_err());
        assert!(normalize(0, 0, 0).is_err());
        assert!(normalize(0, 0, 65537).is_err());
    }

    #[test]
    fn non_gui_live_thread_falls_back_cleanly_while_exited_thread_fails() {
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: thread ID query on the current OS thread without calling any User32 GUI API.
            let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
            tid_tx.send(tid).unwrap();
            let _ = stop_rx.recv();
        });
        let tid = tid_rx.recv().unwrap();
        let info = raw_gui_info(tid).expect("live non-GUI thread (conhost model) must succeed");
        assert!(info.hwndCapture.0.is_null());
        assert!(!thread_keyboard_layout(tid).0.is_null());
        stop_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(
            raw_gui_info(tid).is_err(),
            "exited thread must still fail GetGUIThreadInfo"
        );
    }

    #[test]
    fn wheel_geometry_tolerates_input_revision_drift_but_rejects_geometric_changes() {
        let base = crate::window::tests::snapshot();
        assert!(check_geometry(&base, &base).is_ok());
        assert!(check_wheel_geometry(&base, &base).is_ok());

        // Non-geometric WinEvents (title, scrollbar, tooltip) advance input_revision only.
        let mut input_drift = base.clone();
        input_drift.input_revision += 1;
        assert!(matches!(
            check_geometry(&base, &input_drift),
            Err(Error::StaleGeometry)
        ));
        assert!(check_wheel_geometry(&base, &input_drift).is_ok());
        // Idle move_pointer tolerates non-geometric input_revision drift while
        // held-button moves still enforce strict input_revision equality.
        assert!(check_move_geometry(&base, &input_drift, true).is_ok());
        assert!(matches!(
            check_move_geometry(&base, &input_drift, false),
            Err(Error::StaleGeometry)
        ));
        // Any geometric change must still fail idle move_pointer validation.
        let mut idle_moved = base.clone();
        idle_moved.position_revision += 1;
        assert!(matches!(
            check_move_geometry(&base, &idle_moved, true),
            Err(Error::StaleGeometry)
        ));
    }

    #[test]
    fn idle_move_pointer_tolerates_input_revision_drift_while_held_move_requires_strict_match() {
        let base = crate::window::tests::snapshot();

        // Non-geometric WinEvents (e.g. Chrome hover tooltip/title/status
        // updates) only advance `input_revision`: idle moves must pass while
        // held-button drags must still reject strictly.
        let mut drift = base.clone();
        drift.input_revision = base.input_revision.wrapping_add(3);
        assert!(check_move_geometry(&base, &drift, true).is_ok());
        assert!(matches!(
            check_move_geometry(&base, &drift, false),
            Err(Error::StaleGeometry)
        ));

        // Position, layout, client/window bounds, DPI, and HWND identity
        // changes must still be rejected for BOTH idle and held moves.
        for mutate in [
            |s: &mut WindowSnapshot| s.position_revision += 1,
            |s: &mut WindowSnapshot| s.layout_revision += 1,
            |s: &mut WindowSnapshot| s.client.left += 1,
            |s: &mut WindowSnapshot| s.window.right += 1,
            |s: &mut WindowSnapshot| s.dpi = 144,
            |s: &mut WindowSnapshot| s.id = crate::window::tests::window_id(99),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert!(matches!(
                check_move_geometry(&base, &changed, true),
                Err(Error::StaleGeometry)
            ));
            assert!(matches!(
                check_move_geometry(&base, &changed, false),
                Err(Error::StaleGeometry)
            ));
        }
    }

    #[test]
    fn wheel_geometry_rejects_geometric_changes_after_input_drift_check() {
        let base = crate::window::tests::snapshot();

        // Any geometric, layout, DPI, or identity change must still reject wheel input.
        let mut moved = base.clone();
        moved.position_revision += 1;
        assert!(matches!(
            check_wheel_geometry(&base, &moved),
            Err(Error::StaleGeometry)
        ));

        let mut relayout = base.clone();
        relayout.layout_revision += 1;
        assert!(matches!(
            check_wheel_geometry(&base, &relayout),
            Err(Error::StaleGeometry)
        ));

        let mut resized_client = base.clone();
        resized_client.client.right += 1;
        assert!(matches!(
            check_wheel_geometry(&base, &resized_client),
            Err(Error::StaleGeometry)
        ));

        let mut resized_window = base.clone();
        resized_window.window.bottom += 1;
        assert!(matches!(
            check_wheel_geometry(&base, &resized_window),
            Err(Error::StaleGeometry)
        ));

        let mut dpi_changed = base.clone();
        dpi_changed.dpi = 144;
        assert!(matches!(
            check_wheel_geometry(&base, &dpi_changed),
            Err(Error::StaleGeometry)
        ));

        let mut other_id = base.clone();
        other_id.id = crate::window::tests::window_id(2);
        assert!(matches!(
            check_wheel_geometry(&base, &other_id),
            Err(Error::StaleGeometry)
        ));
    }

    #[test]
    fn right_shift_and_numlock_normalize_extended_flag_for_map_and_send_input() {
        let layout = thread_keyboard_layout(0);
        let rshift_ext = KeyIdentity {
            virtual_key: 0xa1,
            scan_code: 0x36,
            extended: true,
        };
        let rshift_plain = KeyIdentity {
            extended: false,
            ..rshift_ext
        };
        assert_eq!(map_key(rshift_ext, layout).unwrap(), 0xa1);
        assert_eq!(map_key(rshift_plain, layout).unwrap(), 0xa1);

        let numlock_ext = KeyIdentity {
            virtual_key: 0x90,
            scan_code: 0x45,
            extended: true,
        };
        assert_eq!(map_key(numlock_ext, layout).unwrap(), 0x90);

        let rctrl = KeyIdentity {
            virtual_key: 0xa3,
            scan_code: 0x1d,
            extended: true,
        };
        assert_eq!(map_key(rctrl, layout).unwrap(), 0xa3);

        // SAFETY: keyboard_input always initializes the `ki` union variant.
        let rshift_flags = unsafe { keyboard_input(rshift_ext, true).Anonymous.ki.dwFlags };
        assert!(rshift_flags.contains(KEYEVENTF_SCANCODE));
        assert!(!rshift_flags.contains(KEYEVENTF_EXTENDEDKEY));

        // SAFETY: keyboard_input always initializes the `ki` union variant.
        let rctrl_flags = unsafe { keyboard_input(rctrl, true).Anonymous.ki.dwFlags };
        assert!(rctrl_flags.contains(KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY));

        // SAFETY: keyboard_input always initializes the `ki` union variant.
        let numlock_flags = unsafe { keyboard_input(numlock_ext, true).Anonymous.ki.dwFlags };
        assert!(numlock_flags.contains(KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY));
    }

    #[test]
    fn cancel_pointer_clears_same_thread_sibling_capture_after_origin_closes() {
        use std::sync::OnceLock;
        use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
        use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
        use windows::core::w;

        // Custom WndProc that swallows WM_CANCELMODE without releasing capture
        // and only releases capture on WM_KEYDOWN(VK_ESCAPE) — modelling a
        // browser tab-drag controller or modal drag loop after origin HWND closes.
        unsafe extern "system" fn escape_only_proc(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if message == WM_CANCELMODE {
                return LRESULT(0);
            }
            if message == WM_KEYDOWN && wparam.0 == 0x1b {
                // SAFETY: releases capture owned by this test's own window.
                unsafe {
                    let _ = ReleaseCapture();
                }
                return LRESULT(0);
            }
            // SAFETY: default handling for all other messages on our test class.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }

        static CLASS: OnceLock<()> = OnceLock::new();
        CLASS.get_or_init(|| {
            // SAFETY: static test window class in this process only.
            unsafe {
                assert_ne!(
                    RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(escape_only_proc),
                        hInstance: HINSTANCE::default(),
                        lpszClassName: w!("AnyRemote.Test.EscapeOnlySibling"),
                        ..Default::default()
                    }),
                    0
                );
            }
        });

        // SAFETY: Creates hidden top-level test windows on this test thread; both are destroyed below.
        let (origin, sibling) = unsafe {
            let origin = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("closed drag origin"),
                WS_POPUP,
                10,
                10,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let sibling = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("AnyRemote.Test.EscapeOnlySibling"),
                w!("escape-only drag target"),
                WS_POPUP,
                40,
                40,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            (origin, sibling)
        };

        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(origin).unwrap();

        // SAFETY: Transfer capture to sibling and destroy origin (tab merge).
        unsafe {
            SetCapture(sibling);
            let _ = DestroyWindow(origin);
        }

        let origins = [PointerTarget::Window(
            tracked.clone(),
            WindowMotion {
                down: None,
                translation: None,
            },
        )];
        let scope = [tracked];
        let mut gesture = DesktopGesture::default();

        // First pass: WM_CANCELMODE swallowed -> Escape posted -> CleanupPending.
        let first = cancel_pointer(&origins, &scope, &mut gesture, None, false);

        // SAFETY: Pump posted Escape messages queued for this thread's test sibling window.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, Some(sibling), 0, 0, PM_REMOVE).as_bool() {
                let _ = DispatchMessageW(&msg);
            }
        }

        // Second pass: capture is now clear -> cancel_pointer succeeds!
        let second = cancel_pointer(&origins, &scope, &mut gesture, None, false);

        // SAFETY: Release any leftover capture and destroy the sibling test window.
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(sibling);
        }

        assert!(
            matches!(first, Err(Error::CleanupPending)),
            "expected CleanupPending before Escape is processed, got {first:?}"
        );
        second.expect("second cancel_pointer must succeed once sibling processes Escape");
    }

    static CONTROLLER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn dead_origin_retains_same_thread_sibling_ownership_and_rejects_foreign_windows() {
        let _guard = CONTROLLER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
        use windows::core::w;

        // SAFETY: Creates hidden test windows on this test thread; both are cleaned up below.
        let (origin, sibling) = unsafe {
            let origin = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("merged tab origin"),
                WS_POPUP | WS_VISIBLE,
                10,
                10,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let sibling = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("merge target sibling"),
                WS_POPUP | WS_VISIBLE,
                40,
                40,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            (origin, sibling)
        };

        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(origin).unwrap();
        let original = tracked.snapshot_settled().unwrap();
        let mut controller = InputController::new(tracked.clone()).unwrap();
        let scope = ClickReset::new(
            controller.keyboard.backend().click_reset.clone(),
            ClickTarget::Window(original.id),
        );
        controller
            .keyboard(1, &[KeyboardEvent::KeyboardReset { epoch: 1 }])
            .unwrap();
        drop(scope);
        controller.pointer_targets.push((
            Button::Left,
            PointerTarget::Window(tracked.clone(), WindowMotion::new(&original)),
        ));
        struct NoopButtons;
        impl anyremote_input::ButtonBackend for NoopButtons {
            type Error = std::convert::Infallible;
            fn insert(&mut self, _: Button, _: bool) -> Result<(), Self::Error> {
                Ok(())
            }
        }
        controller
            .buttons
            .set(Button::Left, true, &mut NoopButtons)
            .unwrap();

        // SAFETY: Transfer capture to same-thread sibling and destroy origin (tab merge).
        unsafe {
            SetCapture(sibling);
            let _ = DestroyWindow(origin);
        }

        assert!(
            matches!(tracked.validate(), Err(Error::Closed | Error::StaleTarget)),
            "origin HWND must report closed after DestroyWindow"
        );
        assert!(
            tracked.owns_cleanup_thread_capture(sibling).unwrap(),
            "dead origin must still recognize live same-thread sibling capture"
        );
        // SAFETY: read-only desktop handle check against foreign window ownership.
        let desktop_hwnd = unsafe { GetDesktopWindow() };
        assert!(
            !tracked.owns_cleanup_thread_capture(desktop_hwnd).unwrap(),
            "dead origin must reject foreign windows"
        );

        // Even after origin destruction, thread_drag_owner must NOT error with
        // Error::Closed; it either classifies the sibling or returns Ok(None)
        // if an external window currently holds foreground on the host desktop.
        let classification = controller.thread_drag_owner(&original, &original);

        // Clear synthetic button state, release capture, and destroy sibling.
        controller
            .buttons
            .set(Button::Left, false, &mut NoopButtons)
            .unwrap();
        controller.pointer_targets.clear();
        // SAFETY: Releases this test thread's capture and destroys its own test HWND.
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(sibling);
        }

        assert!(
            classification.is_ok(),
            "dead-origin thread_drag_owner must not fail with Closed: {classification:?}"
        );
    }

    #[test]
    fn hidden_origin_during_tab_merge_classifies_as_sibling_pending_instead_of_none() {
        let _guard = CONTROLLER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use windows::{
            Win32::UI::{
                Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
                WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, SW_HIDE, SetForegroundWindow, ShowWindow,
                    WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
                },
            },
            core::w,
        };

        let tracker = WindowTracker::new().unwrap();
        // SAFETY: creates two visible same-thread test windows on this desktop
        // and destroys them before returning.
        let (origin, sibling) = unsafe {
            let origin = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("hidden-merge-origin"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                -10_000,
                -10_000,
                200,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let sibling = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("hidden-merge-sibling"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                -9_700,
                -10_000,
                200,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let _ = SetForegroundWindow(origin);
            (origin, sibling)
        };

        let tracked = tracker.track(origin).unwrap();
        let original = tracked.snapshot().unwrap();
        let mut controller = InputController::new(tracked.clone()).unwrap();
        let scope = ClickReset::new(
            controller.keyboard.backend().click_reset.clone(),
            ClickTarget::Window(original.id),
        );
        controller
            .keyboard(1, &[KeyboardEvent::KeyboardReset { epoch: 1 }])
            .unwrap();
        drop(scope);
        controller.pointer_targets.push((
            Button::Left,
            PointerTarget::Window(tracked.clone(), WindowMotion::new(&original)),
        ));
        struct NoopButtons;
        impl anyremote_input::ButtonBackend for NoopButtons {
            type Error = std::convert::Infallible;
            fn insert(&mut self, _: Button, _: bool) -> Result<(), Self::Error> {
                Ok(())
            }
        }
        controller
            .buttons
            .set(Button::Left, true, &mut NoopButtons)
            .unwrap();

        // Simulate Chrome hiding the 1-tab window (`SW_HIDE`) while keeping the
        // HWND alive and transferring capture to the sibling tab-strip window.
        // SAFETY: updates only this test thread's own test windows.
        unsafe {
            SetCapture(sibling);
            let _ = ShowWindow(origin, SW_HIDE);
        }

        // `tracked.validate()` is still Ok(()) because `origin` was hidden, not destroyed.
        assert!(tracked.validate().is_ok());
        // Pass stale `original` (visible=true, foreground=true) just as
        // `try_retire_active_retaining_drag` does when Catalog retires the hidden root.
        let classification = controller.thread_drag_owner(&original, &original);
        // SAFETY: check whether foreground stayed on this test thread or moved externally.
        let fg = unsafe { GetForegroundWindow() };
        let fg_is_ours = fg.0.is_null() || fg == origin || fg == sibling;

        controller
            .buttons
            .set(Button::Left, false, &mut NoopButtons)
            .unwrap();
        controller.pointer_targets.clear();
        // SAFETY: cleans up capture and destroys both test windows.
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(origin);
            let _ = DestroyWindow(sibling);
        }

        let owner = classification.expect("hidden-origin thread_drag_owner must succeed");
        if fg_is_ours {
            assert!(
                matches!(
                    owner,
                    Some(ThreadDragOwner::SiblingActive(_) | ThreadDragOwner::SiblingPending(_))
                ),
                "hidden origin with same-thread sibling capture must classify as sibling drag, got {owner:?}"
            );
        }
    }

    #[test]
    fn ordinary_window_bounds_preserve_nonclient_controls_while_system_drag_checks_client() {
        let window = crate::Rect {
            left: 100,
            top: 100,
            right: 500,
            bottom: 400,
        };
        let client = crate::Rect {
            left: 108,
            top: 151,
            right: 475,
            bottom: 392,
        };
        // Nonclient menu bar pixel above client.top and scrollbar pixel past client.right.
        let menu_px = POINT { x: 140, y: 140 };
        let scroll_px = POINT { x: 485, y: 250 };
        let outside_px = POINT { x: 520, y: 90 };

        assert_eq!(
            routed_motion_point(
                system_drag::CaptureRoute::Scoped,
                false,
                client,
                window,
                menu_px,
                HeldPointerBounds::OrdinaryWindow,
            )
            .unwrap(),
            menu_px
        );
        assert_eq!(
            routed_motion_point(
                system_drag::CaptureRoute::Scoped,
                false,
                client,
                window,
                scroll_px,
                HeldPointerBounds::OrdinaryWindow,
            )
            .unwrap(),
            scroll_px
        );
        assert_eq!(
            routed_motion_point(
                system_drag::CaptureRoute::Scoped,
                false,
                client,
                window,
                outside_px,
                HeldPointerBounds::OrdinaryWindow,
            )
            .unwrap(),
            POINT { x: 499, y: 100 }
        );
        // OrdinaryClient still clamps strictly to native client.
        assert_eq!(
            routed_motion_point(
                system_drag::CaptureRoute::Scoped,
                false,
                client,
                window,
                menu_px,
                HeldPointerBounds::OrdinaryClient,
            )
            .unwrap(),
            POINT { x: 140, y: 151 }
        );
        // System OLE drag still requires points inside native client.
        assert!(matches!(
            routed_motion_point(
                system_drag::CaptureRoute::System(HWND(std::ptr::dangling_mut())),
                false,
                client,
                window,
                menu_px,
                HeldPointerBounds::OrdinaryWindow,
            ),
            Err(Error::OutsideTarget)
        ));
    }
}
