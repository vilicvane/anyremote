//! One native show-state write, separate from the actor's placement ownership.
//!
//! WINDOWPLACEMENT coordinates are workspace coordinates. They are never passed
//! to SetWindowPos or reconstructed from a physical window rectangle. Nothing in
//! this module restores on Drop or decides when viewport restoration is safe.

use anyhow::{Result, ensure};
use anyremote_session::{WindowMode, WindowModeAction};
use anyremote_windows_control::{Error as ControlError, Rect, TrackedWindow, WindowSnapshot};
use windows::Win32::{
    Foundation::{GetLastError, POINT, RECT, SetLastError, WIN32_ERROR},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow},
    UI::WindowsAndMessaging::*,
};

mod worker;
pub(crate) use worker::{Completion, Worker};

/// Exact native values, captured in PMv2. `normal` is NOT a screen rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub flags: u32,
    pub show_command: u32,
    pub minimum: [i32; 2],
    pub maximum: [i32; 2],
    pub normal: Rect,
    window_id: u64,
}

impl Placement {
    /// Native readback, including the saved normal rectangle while minimized.
    /// Show variants 1/4 and 2/7 have the same observed mode. ASYNC is an API
    /// delivery option, not a persistent restore target; no other flag is lost.
    pub(crate) fn matches_actual(&self, actual: &Observation) -> bool {
        let value = actual.placement;
        self.window_id == actual.identity[0]
            && mode_from_show(self.show_command) == Some(actual.mode)
            && self.flags & !WPF_ASYNCWINDOWPLACEMENT.0 == value.flags & !WPF_ASYNCWINDOWPLACEMENT.0
            && self.normal == value.normal
            && self.maximum == value.maximum
            && (self.flags & WPF_SETMINPOSITION.0 == 0 || self.minimum == value.minimum)
    }

    fn read(target: &TrackedWindow) -> Result<Self> {
        let mut value = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: fixed-size caller-owned output, no message or remote pointer.
        unsafe { GetWindowPlacement(target.hwnd(), &mut value) }?;
        Ok(Self {
            flags: value.flags.0,
            show_command: value.showCmd,
            minimum: [value.ptMinPosition.x, value.ptMinPosition.y],
            maximum: [value.ptMaxPosition.x, value.ptMaxPosition.y],
            normal: rectangle(value.rcNormalPosition),
            window_id: target.id().value(),
        })
    }

    fn synchronous(self) -> WINDOWPLACEMENT {
        WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            // Posting native work would detach its lifetime from our worker's
            // completion. Preserve every other original flag, including restore-max.
            flags: WINDOWPLACEMENT_FLAGS(self.flags & !WPF_ASYNCWINDOWPLACEMENT.0),
            showCmd: self.show_command,
            ptMinPosition: POINT {
                x: self.minimum[0],
                y: self.minimum[1],
            },
            ptMaxPosition: POINT {
                x: self.maximum[0],
                y: self.maximum[1],
            },
            rcNormalPosition: RECT {
                left: self.normal.left,
                top: self.normal.top,
                right: self.normal.right,
                bottom: self.normal.bottom,
            },
        }
    }
}

/// Scalar, Send observation of the already retained target. A numeric HWND here
/// cannot create authority: every operation still requires its TrackedWindow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub window: Rect,
    pub client: Rect,
    pub dpi: u32,
    pub visible: bool,
    pub enabled: bool,
    pub monitor_dpi: u32,
    pub device: [u16; 32],
    placement: Placement,
    mode: WindowMode,
    identity: [u64; 5],
    revisions: [u64; 3],
    monitor: Rect,
    work: Rect,
}

impl Observation {
    pub(crate) fn mode(self) -> WindowMode {
        self.mode
    }
    pub(crate) fn placement(self) -> Placement {
        self.placement
    }

    /// Geometry ownership includes observed position/layout A-to-B-to-A changes.
    /// Focus/input invalidation alone does not relinquish saved placement. The
    /// stronger input revision is still required for each coherent native sample.
    pub(crate) fn same_placement(&self, other: &Self) -> bool {
        let mut first = *self;
        first.revisions[2] = other.revisions[2];
        first == *other
    }

    /// True when two post-write observations describe the exact same window
    /// identity, show state, placement, geometry, and monitor, ignoring only
    /// trailing WinEvent revision bumps emitted by our own ShowWindow call.
    pub(crate) fn same_settled_state(&self, other: &Self) -> bool {
        let mut first = *self;
        first.revisions = other.revisions;
        first == *other
    }

    /// Recheck native restore intent after the separate viewport geometry gate.
    /// A display rollback may change ordinary physical geometry, but does not
    /// authorize adopting new hidden restore bounds, flags or min/max positions.
    pub(crate) fn matches_display_restoration(&self, managed: &Self) -> bool {
        if self.same_placement(managed) {
            return true;
        }
        if self.identity != managed.identity
            || self.mode != managed.mode
            || self.device != managed.device
            || self.visible != managed.visible
            || self.enabled != managed.enabled
            || self.dpi == managed.dpi
            || self.dpi != self.monitor_dpi
            || managed.dpi != managed.monitor_dpi
        {
            return false;
        }
        let mut expected = managed.placement;
        if self.mode == WindowMode::Normal {
            // For a normal window rcNormal is its observed outer rectangle in
            // workspace coordinates (screen coordinates for tool windows).
            // Only allow a change that follows the same observed rectangle,
            // with every coordinate-space offset unchanged. An unknown work
            // area conversion is preserved rather than guessed.
            let offsets = |value: &Self| {
                let normal = value.placement.normal;
                let outer = value.window;
                [
                    i64::from(normal.left) - i64::from(outer.left),
                    i64::from(normal.top) - i64::from(outer.top),
                    i64::from(normal.right) - i64::from(outer.right),
                    i64::from(normal.bottom) - i64::from(outer.bottom),
                ]
            };
            if offsets(self) != offsets(managed) {
                return false;
            }
            expected.normal = self.placement.normal;
        }
        // While minimized/maximized, rcNormal is hidden and cannot be inferred
        // from the visible rectangle. Require it to remain exactly managed.
        self.placement == expected
    }

    pub(crate) fn matches_snapshot(&self, snapshot: &WindowSnapshot) -> bool {
        self.identity == identity(snapshot)
            && self.revisions == revisions(snapshot)
            && self.window == snapshot.window
            && self.client == snapshot.client
            && self.dpi == snapshot.dpi
            && self.visible == snapshot.visible
            && self.enabled == snapshot.enabled
            && mode(snapshot, self.placement) == Some(self.mode)
    }
}

pub(crate) fn inspect(target: &TrackedWindow) -> Result<Observation> {
    let _pixels = crate::native::PhysicalPixels::new()?;
    let first = target.snapshot()?;
    let placement = Placement::read(target)?;
    let display = display(target)?;
    let last_placement = Placement::read(target)?;
    let last_display = self::display(target)?;
    let last = target.snapshot()?;
    let Some(mode) = mode(&first, placement) else {
        return Err(ControlError::StateChanged.into());
    };
    let value = Observation {
        window: first.window,
        client: first.client,
        dpi: first.dpi,
        visible: first.visible,
        enabled: first.enabled,
        monitor_dpi: display.3,
        device: display.0,
        monitor: display.1,
        work: display.2,
        placement,
        mode,
        identity: identity(&first),
        revisions: revisions(&first),
    };
    ensure!(
        placement == last_placement && display == last_display && value.matches_snapshot(&last),
        ControlError::StateChanged
    );
    Ok(value)
}

fn identity(snapshot: &WindowSnapshot) -> [u64; 5] {
    [
        snapshot.id.value(),
        snapshot.hwnd.0 as u64,
        u64::from(snapshot.pid),
        u64::from(snapshot.thread_id),
        snapshot.owner.map_or(0, |owner| owner.0 as u64),
    ]
}
fn revisions(snapshot: &WindowSnapshot) -> [u64; 3] {
    [
        snapshot.position_revision,
        snapshot.layout_revision,
        snapshot.input_revision,
    ]
}
fn mode(snapshot: &WindowSnapshot, placement: Placement) -> Option<WindowMode> {
    let value = mode_from_show(placement.show_command)?;
    (snapshot.minimized == (value == WindowMode::Minimized)
        && snapshot.maximized == (value == WindowMode::Maximized))
        .then_some(value)
}
fn mode_from_show(command: u32) -> Option<WindowMode> {
    Some(match command as i32 {
        1 | 4 | 5 | 8 => WindowMode::Normal,
        2 | 6 | 7 | 11 => WindowMode::Minimized,
        3 => WindowMode::Maximized,
        _ => return None,
    })
}
fn rectangle(value: RECT) -> Rect {
    Rect {
        left: value.left,
        top: value.top,
        right: value.right,
        bottom: value.bottom,
    }
}
fn display(target: &TrackedWindow) -> Result<([u16; 32], Rect, Rect, u32)> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: read-only borrowed monitor, correctly sized local output.
    unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(target.hwnd(), MONITOR_DEFAULTTONEAREST),
            &mut info.monitorInfo,
        )
        .ok()?;
    }
    Ok((
        info.szDevice,
        rectangle(info.monitorInfo.rcMonitor),
        rectangle(info.monitorInfo.rcWork),
        crate::native::monitor_dpi(target)?,
    ))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Action {
    Mode(WindowModeAction),
    /// The sole placement owner supplies the original record only after its
    /// display/viewport obligations permit that restoration. No automatic write.
    Restore(Placement),
}

impl Action {
    pub(super) fn expected_mode(self, before: Observation) -> Option<WindowMode> {
        match self {
            Self::Mode(WindowModeAction::Minimize) => Some(WindowMode::Minimized),
            Self::Mode(WindowModeAction::Maximize) => Some(WindowMode::Maximized),
            Self::Mode(WindowModeAction::ShowNormal) => Some(WindowMode::Normal),
            Self::Mode(WindowModeAction::Restore) => {
                if before.mode == WindowMode::Minimized
                    && before.placement.flags & WPF_RESTORETOMAXIMIZED.0 != 0
                {
                    Some(WindowMode::Maximized)
                } else {
                    Some(WindowMode::Normal)
                }
            }
            Self::Restore(placement) => mode_from_show(placement.show_command),
        }
    }

    fn prepare(self, target: &TrackedWindow, expected: Observation) -> Result<()> {
        let current = inspect(target)?;
        ensure!(
            expected.same_placement(&current),
            ControlError::StateChanged
        );
        if let Self::Restore(placement) = self {
            ensure!(
                placement.window_id == current.identity[0],
                "saved placement belongs to another retained window"
            );
        }
        ensure!(
            current.visible && current.enabled && current.identity[4] == 0,
            "native mode requires the admitted visible, enabled independent root"
        );
        // SAFETY: read only the validated root's style. Zero is a valid result;
        // its error channel is explicitly cleared first.
        let style = unsafe {
            SetLastError(WIN32_ERROR(0));
            let style = GetWindowLongPtrW(target.hwnd(), GWL_STYLE) as u32;
            ensure!(
                style != 0 || GetLastError().0 == 0,
                windows::core::Error::from_thread()
            );
            style
        };
        ensure!(
            style & WS_CHILD.0 == 0,
            "window-mode target is a child window"
        );
        let capability = match self {
            Self::Mode(WindowModeAction::Minimize) => Some(WS_MINIMIZEBOX.0),
            Self::Mode(WindowModeAction::Maximize) => Some(WS_MAXIMIZEBOX.0),
            _ => None,
        };
        ensure!(
            capability.is_none_or(|flag| style & flag != 0),
            "window style does not expose the requested native mode"
        );
        let max = match self {
            Self::Mode(WindowModeAction::Maximize) => true,
            Self::Mode(WindowModeAction::Restore) => {
                current.mode == WindowMode::Minimized
                    && current.placement.flags & WPF_RESTORETOMAXIMIZED.0 != 0
            }
            Self::Restore(placement) => placement.show_command == SW_SHOWMAXIMIZED.0 as u32,
            _ => false,
        };
        let explicit_minimized_restore = matches!(self, Self::Mode(WindowModeAction::Restore))
            && current.mode == WindowMode::Minimized;
        if max && !explicit_minimized_restore {
            // SAFETY: read-only exact root foreground check. Never acquire focus.
            let foreground = unsafe { GetForegroundWindow() };
            ensure!(foreground == target.hwnd(), ControlError::NotForeground);
        }
        Ok(())
    }

    fn execute(self, target: &TrackedWindow, expected: Observation) -> Result<()> {
        match self {
            Self::Mode(WindowModeAction::ShowNormal) => {
                let mut value = expected.placement.synchronous();
                value.flags.0 &= !WPF_RESTORETOMAXIMIZED.0;
                value.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                // SAFETY: synchronous single write to the immediately revalidated
                // retained root. Native owns this local value only for this call.
                unsafe { SetWindowPlacement(target.hwnd(), &value) }?;
            }
            Self::Mode(action) => {
                let show = match action {
                    WindowModeAction::Minimize => SW_SHOWMINNOACTIVE,
                    WindowModeAction::Maximize => SW_SHOWMAXIMIZED,
                    WindowModeAction::Restore if expected.mode == WindowMode::Minimized => {
                        SW_RESTORE
                    }
                    WindowModeAction::Restore => SW_SHOWNOACTIVATE,
                    WindowModeAction::ShowNormal => unreachable!(),
                };
                // SAFETY: one synchronous mode operation on the admitted root.
                // The return means previously visible, NOT success. Actual mode
                // is always established separately from the post-call readback.
                let _ = unsafe { ShowWindow(target.hwnd(), show) };
            }
            Self::Restore(placement) => {
                let mut value = placement.synchronous();
                value.showCmd = match mode_from_show(placement.show_command) {
                    Some(WindowMode::Normal) => SW_SHOWNOACTIVATE.0 as u32,
                    Some(WindowMode::Minimized) => SW_SHOWMINNOACTIVE.0 as u32,
                    _ => placement.show_command,
                };
                // SAFETY: restore this root's captured workspace placement only.
                // The actor owns sequencing with viewport and display cleanup.
                unsafe { SetWindowPlacement(target.hwnd(), &value) }?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "native/ownership_tests.rs"]
mod ownership_tests;
