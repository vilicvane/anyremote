//! Event-driven capture of a Windows window or monitor using WGC.
//!
//! Capture objects are bound to their creating MTA thread. Notifications only
//! wake that thread; [`Capture::try_frame`] drains at most two pending surfaces
//! and returns the newest usable frame. No runtime, worker or polling timer is
//! created by this library. GPU frames own their textures and outlive the pool.
//! The creating thread must service Windows messages for source-close events;
//! a free-threaded frame pool does not remove that requirement. See the example.
//!
//! Requires Windows 10 version 2004 (Build 19041) or later; uses native
//! `GraphicsCaptureSession.MinUpdateInterval` pacing when supported (Windows 11 24H2+).
//! Window capture does not grant access to UAC's secure desktop. Protected
//! content and minimized windows remain subject to Windows capture restrictions.
#![cfg(windows)]
#![doc = include_str!("../README.md")]

mod backend;
mod rate {
    pub fn interval_100ns(fps: u16) -> i64 {
        if fps == 0 {
            0
        } else {
            i64::from(10_000_000_u32.div_ceil(u32::from(fps)))
        }
    }
}
use anyremote_windows_graphics::{Device, DeviceKind, DevicePolicy, Image};
use std::{fmt, sync::Arc};
use windows::Win32::{
    Foundation::HWND,
    Graphics::{
        Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D},
        Gdi::HMONITOR,
    },
};

/// The source; the caller owns the lifetime of the window or display topology.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// A native top-level window, including its non-client content.
    Window(HWND),
    /// The compositor output for an entire monitor.
    Monitor(HMONITOR),
}
/// Capture policy, applied before the first frame can be produced.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Include the Windows cursor in captured pixels.
    pub cursor: bool,
    /// Include secondary windows in WGC composition (window sources only).
    pub include_secondary_windows: bool,
    /// Native capture producer limit, or zero for unlimited. This sets WGC's
    /// minimum update interval, not the application's display refresh phase.
    pub max_fps: u16,
    /// Explicitly permit WARP if hardware device creation fails in [`Capture::start`].
    /// Ignored by [`Capture::start_with_device`], which uses the supplied device.
    pub allow_software: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            cursor: false,
            include_secondary_windows: false,
            max_fps: 60,
            allow_software: false,
        }
    }
}
/// Stable error classification; Windows HRESULT remains available separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Invalid target or capture configuration.
    InvalidArgument,
    /// The source window or monitor capture has closed.
    SourceClosed,
    /// Windows or graphics resource failure, including device loss.
    Platform,
}
/// A capture error with its original source chain.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    source: anyhow::Error,
}
impl Error {
    pub(crate) fn platform(source: anyhow::Error) -> Self {
        Self {
            kind: ErrorKind::Platform,
            source,
        }
    }
    pub(crate) fn source_closed(source: anyhow::Error) -> Self {
        Self {
            kind: ErrorKind::SourceClosed,
            source,
        }
    }
    pub(crate) fn invalid_source(source: anyhow::Error) -> Self {
        Self {
            kind: ErrorKind::InvalidArgument,
            source,
        }
    }
    fn invalid(reason: &'static str) -> Self {
        Self {
            kind: ErrorKind::InvalidArgument,
            source: anyhow::anyhow!(reason),
        }
    }
    /// Broad category suitable for control flow.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
    /// Original Windows HRESULT, when the failure originated in a Windows API.
    pub fn hresult(&self) -> Option<i32> {
        self.source
            .chain()
            .find_map(|e| e.downcast_ref::<windows::core::Error>().map(|e| e.code().0))
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.source)
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// An active window or monitor capture. Drop unsubscribes and synchronously
/// closes the session and pool. Windows teardown can block without a deadline;
/// applications needing bounded shutdown must isolate the capture process.
/// This type is deliberately neither Send nor Sync.
pub struct Capture(backend::WindowCapture);
impl Capture {
    /// Start on an MTA thread. An existing STA returns an error and is unchanged.
    /// This thread must keep a Win32 message pump running for source closure and
    /// native teardown. Frame callbacks alone do not service item notifications.
    /// The callback can run concurrently on WGC threads and may run during start.
    /// It must only signal a wakeup, must not block or panic, and must not call
    /// back into this capture. In-flight notifications can race with Drop.
    pub fn start(
        target: Target,
        options: Options,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        Self::validate_target(target, options)?;
        let policy = if options.allow_software {
            DevicePolicy::HardwareOrWarp
        } else {
            DevicePolicy::Hardware
        };
        let device = Device::new(policy).map_err(|e| Error::platform(e.into()))?;
        Self::start_with_device(device, target, options, wake)
    }
    /// Start capture using the same shared device as a converter, encoder or
    /// compositor. Thread, callback and message-pump requirements match [`Self::start`].
    /// `options.allow_software` does not replace or change the supplied device.
    pub fn start_with_device(
        device: Arc<Device>,
        target: Target,
        options: Options,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        Self::validate_target(target, options)?;
        backend::WindowCapture::start(device, target, options, Arc::new(wake)).map(Self)
    }
    fn validate_target(target: Target, options: Options) -> Result<(), Error> {
        if matches!(target, Target::Window(h) if h.0.is_null())
            || matches!(target,Target::Monitor(h) if h.0.is_null())
        {
            return Err(Error::invalid("capture target must not be null"));
        }
        if options.include_secondary_windows && matches!(target, Target::Monitor(_)) {
            return Err(Error::invalid(
                "secondary windows apply only to a window target",
            ));
        }
        Ok(())
    }
    /// Return the newest frame without CPU pixel readback. `None` means idle or
    /// an incomplete resize frame. Source closure is terminal for this object.
    /// A GPU-PV shared-surface dependency wait may occur before the owned copy.
    pub fn try_frame(&mut self) -> Result<Option<Frame>, Error> {
        if self.0.is_closed() {
            return Err(Error {
                kind: ErrorKind::SourceClosed,
                source: anyhow::anyhow!("capture source closed"),
            });
        }
        let captured = self.0.try_latest_image().map_err(|e| Error {
            kind: if self.0.is_closed() {
                ErrorKind::SourceClosed
            } else {
                ErrorKind::Platform
            },
            source: e,
        })?;
        Ok(captured.map(|frame| Frame {
            image: frame.gpu,
            timestamp: frame.timestamp_100ns,
        }))
    }
    /// Dynamically update WGC's minimum update interval on this live capture
    /// session (`0` removes the producer limit). Does not recreate the frame
    /// pool or invalidate previously captured GPU frames.
    pub fn set_max_fps(&mut self, max_fps: u16) -> Result<(), Error> {
        if self.0.is_closed() {
            return Err(Error {
                kind: ErrorKind::SourceClosed,
                source: anyhow::anyhow!("capture source closed"),
            });
        }
        self.0.set_max_fps(max_fps).map_err(|e| Error {
            kind: if self.0.is_closed() {
                ErrorKind::SourceClosed
            } else {
                ErrorKind::Platform
            },
            source: e,
        })
    }
    /// Whether WGC has reported the source closed.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
    /// True if this instance fell back to the explicitly permitted WARP device.
    pub fn uses_software_device(&self) -> bool {
        self.0.device_kind() == DeviceKind::Warp
    }
}
/// An owned BGRA8 texture, independent of the WGC frame pool.
#[derive(Clone)]
pub struct Frame {
    image: Image,
    timestamp: i64,
}
impl Frame {
    /// Content width and height in physical pixels, excluding buffer padding.
    pub fn size(&self) -> [u32; 2] {
        self.image.size()
    }
    /// WGC SystemRelativeTime in 100 ns QPC units; this is not UTC.
    pub fn timestamp_100ns(&self) -> i64 {
        self.timestamp
    }
    /// Owned D3D11 surface for a compatible GPU encoder or compositor.
    pub fn texture(&self) -> &ID3D11Texture2D {
        self.image.texture()
    }
    /// D3D11 device that owns this texture. Cross-device use requires an explicit copy.
    pub fn device(&self) -> &ID3D11Device {
        self.image.device().raw()
    }
    /// Serialize immediate-context operations using the device's D3D11 lock.
    /// Do not retain the context beyond the callback or perform blocking I/O inside it.
    pub fn with_context<T>(&self, f: impl FnOnce(&ID3D11DeviceContext) -> T) -> T {
        self.image.device().with_context(f)
    }
    /// Explicit blocking readback to tightly packed, top-down BGRA8, preserving
    /// alpha. Normal encoding should use `texture()` without a CPU round trip.
    pub fn read_bgra(&self) -> Result<Vec<u8>, Error> {
        self.image.readback().map_err(|e| Error::platform(e.into()))
    }
    /// Shared-graphics image for a converter or encoder, with owned pixels and
    /// the same device identity as this capture.
    pub fn image(&self) -> &Image {
        &self.image
    }
    /// Transfer the owned image out of this frame. Save the timestamp first if
    /// it is needed by a downstream media timeline.
    pub fn into_image(self) -> Image {
        self.image
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_targets_fail_before_com_or_device_initialization() {
        let err = Capture::start(Target::Window(HWND::default()), Options::default(), || {})
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidArgument);
        assert_eq!(err.hresult(), None);
    }
    #[test]
    fn frame_limits_preserve_native_precision() {
        assert_eq!(rate::interval_100ns(60), 166667);
        assert_eq!(rate::interval_100ns(0), 0);
        assert_eq!(rate::interval_100ns(500), 20000);
    }
    #[test]
    fn dead_window_create_target_errors_classify_as_source_closed_preserving_hresult() {
        use windows::Win32::Foundation::{
            E_INVALIDARG, ERROR_INVALID_STATE, ERROR_INVALID_WINDOW_HANDLE,
        };
        let dead = HWND(0x7FFF_FFFFusize as *mut _);
        for code in [
            E_INVALIDARG,
            windows::core::HRESULT::from_win32(ERROR_INVALID_WINDOW_HANDLE.0),
            windows::core::HRESULT::from_win32(ERROR_INVALID_STATE.0),
        ] {
            let err = backend::classify_create_target_error(
                Target::Window(dead),
                windows::core::Error::from(code),
            );
            assert_eq!(err.kind(), ErrorKind::SourceClosed);
            assert_eq!(err.hresult(), Some(code.0));
        }
        let invalid_state = windows::core::HRESULT::from_win32(ERROR_INVALID_STATE.0);
        let start_err = backend::classify_session_start_error(
            Target::Window(dead),
            windows::core::Error::from(invalid_state),
            "start WGC session",
        );
        assert_eq!(start_err.kind(), ErrorKind::SourceClosed);
        assert_eq!(start_err.hresult(), Some(invalid_state.0));
    }
}
