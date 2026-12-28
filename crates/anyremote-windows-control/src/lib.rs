//! Lifetime-aware observation and input for Windows application windows and displays.
#![doc = include_str!("../README.md")]

#[cfg(windows)]
mod click;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod discovery;
#[cfg(windows)]
mod display;
#[cfg(windows)]
mod error;
#[cfg(windows)]
mod geometry;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod window;

#[cfg(windows)]
pub use discovery::{
    DesktopSnapshot, DiscoveredWindow, UnavailableWindow, prune_stale_legacy_properties,
};
#[cfg(windows)]
pub use display::{
    DisplayId, DisplayObservation, DisplaySnapshot, DisplayTracker, TrackedDisplay,
    observe_displays,
};
#[cfg(windows)]
pub use error::Error;
#[cfg(windows)]
pub use geometry::Rect;
#[cfg(windows)]
pub use input::{
    ALLOWED_PEN_FLAGS, CleanupError, ClientPoint, ControlError, ControlFailure,
    DesktopInputController, DragVisual, DragWorkspace, HeldPointerBounds, HeldPointerMove,
    InputController, MAX_TOUCH_CONTACTS, PointerContactInput, PointerContactPhase, ScreenPoint,
    SourcePointerMove, SyntheticPointerDevice, ThreadDragOwner, WorkspaceDragInput,
    hover_desktop_pointer, hover_desktop_wheel, hover_pointer, hover_wheel,
};
#[cfg(windows)]
pub use window::{TrackedWindow, WindowId, WindowSnapshot, WindowTracker};
