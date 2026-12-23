//! One capture-only consumer for an already-authorized catalog root. The caller
//! retains catalog/session authority and never grants input merely by calling
//! this module. Run `read` on the catalog worker, not the runtime actor.
//!
//! Each request owns a different process/device/capture from the active stream.
//! WGC creation, readback and Close can block, so thread cancellation is not a
//! containment boundary. An abnormal worker shutdown disables this lane for the
//! rest of the Host lifetime; it never restarts CaptureService or a stream.

use anyhow::{Context, Result, ensure};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{FILETIME, HANDLE, WAIT_OBJECT_0},
        Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        System::{
            RemoteDesktop::ProcessIdToSessionId,
            StationsAndDesktops::{
                GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
            },
            Threading::{
                CreateEventW, GetCurrentThreadId, GetProcessTimes, SetEvent, WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetPropW, RemovePropW, SetPropW},
    },
    core::PCWSTR,
};

mod process;
#[cfg(test)]
mod tests;
mod worker;

const MAX_SIZE: [u32; 2] = [
    anyremote_session::MAX_THUMBNAIL_WIDTH,
    anyremote_session::MAX_THUMBNAIL_HEIGHT,
];
const MAX_PNG_BYTES: usize = anyremote_session::MAX_THUMBNAIL_PNG_BYTES;
const MAX_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_REQUEST: usize = 4096;
const MAX_REPLY: usize = 512 * 1024;
const TASK_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_TIMEOUT: Duration = Duration::from_millis(1500);
const MARKER_PREFIX: &str = "AnyRemote.CatalogThumbnail.";
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static UNHEALTHY: AtomicBool = AtomicBool::new(false);

/// A sticky native event shared with the catalog worker's process wait.
#[derive(Clone)]
pub(crate) struct Cancellation(Arc<OwnedHandle>);
impl Cancellation {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: a private unnamed manual-reset event, owned by the returned Arc.
        let raw = unsafe { CreateEventW(None, true, false, None) }?;
        // SAFETY: CreateEventW transfers a new owned handle exactly once.
        Ok(Self(Arc::new(unsafe {
            OwnedHandle::from_raw_handle(raw.0)
        })))
    }
    pub(crate) fn cancel(&self) -> Result<()> {
        // SAFETY: this Arc retains the live event throughout the signal.
        unsafe { SetEvent(self.handle()) }?;
        Ok(())
    }
    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
    pub(crate) fn cancelled(&self) -> bool {
        // SAFETY: this instance owns the queried event; the wait never blocks.
        unsafe { WaitForSingleObject(self.handle(), 0) == WAIT_OBJECT_0 }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Thumbnail {
    pub width: u32,
    pub height: u32,
    /// Lossless PNG payload encoded from straight RGBA/RGB pixels.
    /// Base64-encoded in child IPC JSON so full HiDPI thumbnails stay bounded.
    #[serde(with = "png_ipc")]
    pub png: Vec<u8>,
}

mod png_ipc {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    const MAX_ENCODED_LEN: usize = super::MAX_PNG_BYTES.div_ceil(3) * 4;

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        if encoded.len() > MAX_ENCODED_LEN {
            return Err(D::Error::custom("thumbnail PNG exceeds IPC byte limit"));
        }
        STANDARD.decode(encoded).map_err(D::Error::custom)
    }
}

/// Expected absence of catalog pixels, distinct from a crashed/stalled worker.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Unavailable {
    Hidden,
    Minimized,
    Changed,
    Policy,
    NoFrame,
}
impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "catalog thumbnail unavailable: {self:?}")
    }
}
impl std::error::Error for Unavailable {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Facts {
    hwnd: u64,
    pid: u32,
    thread: u32,
    window: [i32; 4],
    client: [i32; 4],
    dpi: u32,
    visible: bool,
    minimized: bool,
    maximized: bool,
}
impl Facts {
    fn from(snapshot: &WindowSnapshot) -> Self {
        let rect = |r: anyremote_windows_control::Rect| [r.left, r.top, r.right, r.bottom];
        Self {
            hwnd: snapshot.hwnd.0 as u64,
            pid: snapshot.pid,
            thread: snapshot.thread_id,
            window: rect(snapshot.window),
            client: rect(snapshot.client),
            dpi: snapshot.dpi,
            visible: snapshot.visible,
            minimized: snapshot.minimized,
            maximized: snapshot.maximized,
        }
    }
    fn matches(&self, target: &TrackedWindow) -> Result<()> {
        ensure!(
            *self == Self::from(&target.snapshot()?),
            Unavailable::Changed
        );
        Ok(())
    }
    fn validate_size(&self) -> Result<()> {
        let width = i64::from(self.window[2]) - i64::from(self.window[0]);
        let height = i64::from(self.window[3]) - i64::from(self.window[1]);
        ensure!(
            width > 0 && height > 0 && width <= 8192 && height <= 8192,
            "thumbnail source dimensions are outside the bounded capture policy"
        );
        ensure!(
            width * height <= MAX_SOURCE_PIXELS as i64,
            "thumbnail source exceeds 16 megapixels"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Desktop {
    session: u32,
    station: String,
    desktop: String,
}
impl Desktop {
    fn current() -> Result<Self> {
        let mut session = 0;
        // SAFETY: query the calling process/thread and borrowed station/desktop.
        let (station, desktop) = unsafe {
            ProcessIdToSessionId(std::process::id(), &mut session)?;
            (
                GetProcessWindowStation()?,
                GetThreadDesktop(GetCurrentThreadId())?,
            )
        };
        Ok(Self {
            session,
            station: object_name(HANDLE(station.0))?,
            desktop: object_name(HANDLE(desktop.0))?,
        })
    }
}
fn object_name(handle: HANDLE) -> Result<String> {
    let mut name = [0_u16; 256];
    let mut needed = 0;
    // SAFETY: a live borrowed station/desktop and bounded UTF-16 output storage.
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            Some(&mut needed),
        )
    }?;
    let end = name
        .iter()
        .position(|value| *value == 0)
        .context("unterminated desktop name")?;
    Ok(String::from_utf16(&name[..end])?)
}
fn created(process: &crate::native::ProcessLease) -> Result<u64> {
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: read-only query of the retained original process handle.
    unsafe {
        GetProcessTimes(
            process.handle(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }?;
    Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

#[derive(Serialize, Deserialize)]
struct Request {
    facts: Facts,
    process_created: u64,
    desktop: Desktop,
    marker: String,
    cookie: u64,
    cancellation: u64,
    software: bool,
}
#[derive(Debug, Serialize, Deserialize)]
enum Reply {
    Pixels { marker: String, image: Thumbnail },
    Unavailable(Unavailable),
    Cancelled,
    Failed(String),
}

struct Marker {
    target: TrackedWindow,
    name: String,
    wide: Vec<u16>,
    cookie: usize,
}
impl Marker {
    fn new(target: &TrackedWindow) -> Result<Self> {
        target.validate()?;
        let mut nonce = [0_u8; 24];
        // SAFETY: system RNG fills a fixed writable buffer, without key material.
        unsafe { BCryptGenRandom(None, &mut nonce, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok() }?;
        let name = format!(
            "{MARKER_PREFIX}{}",
            nonce[..16]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        let cookie = u64::from_le_bytes(nonce[16..].try_into().unwrap()) as usize | 1;
        let wide = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        // SAFETY: only an independently authorized, validated HWND receives this
        // unique data property. UIPI/access failure is propagated, never bypassed.
        unsafe {
            SetPropW(
                target.hwnd(),
                PCWSTR(wide.as_ptr()),
                Some(HANDLE(cookie as *mut _)),
            )
        }?;
        let marker = Self {
            target: target.clone(),
            name,
            wide,
            cookie,
        };
        marker.validate()?;
        Ok(marker)
    }
    fn validate(&self) -> Result<()> {
        self.target.validate()?;
        validate_marker(self.target.hwnd(), &self.wide, self.cookie)?;
        Ok(())
    }
}
impl Drop for Marker {
    fn drop(&mut self) {
        // SAFETY: destroyed HWNDs lose their properties. Compare our random
        // request-specific value before removal; never remove another lifetime
        // or request's property, even if the tracker's observer has stopped.
        unsafe {
            if GetPropW(self.target.hwnd(), PCWSTR(self.wide.as_ptr())).0 as usize == self.cookie {
                let _ = RemovePropW(self.target.hwnd(), PCWSTR(self.wide.as_ptr()));
            }
        }
    }
}
fn validate_marker(
    hwnd: windows::Win32::Foundation::HWND,
    name: &[u16],
    cookie: usize,
) -> Result<()> {
    // SAFETY: only reads a known request marker on the independently tracked HWND.
    let found = unsafe { GetPropW(hwnd, PCWSTR(name.as_ptr())) };
    ensure!(
        found.0 as usize == cookie && cookie != 0,
        Unavailable::Changed
    );
    Ok(())
}

struct Permit;
impl Drop for Permit {
    fn drop(&mut self) {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// Blocking only on the caller's catalog worker. The caller must keep the
/// original WindowTracker alive and recheck its catalog/session grant before
/// publishing the result. `None` means confirmed cooperative cancellation.
pub(crate) fn read(
    target: &TrackedWindow,
    cancel: &Cancellation,
    software: bool,
) -> Result<Option<Thumbnail>> {
    if cancel.cancelled() {
        return Ok(None);
    }
    ensure!(
        !UNHEALTHY.load(Ordering::Acquire),
        "thumbnail capture disabled after abnormal worker termination"
    );
    ensure!(
        IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok(),
        "a thumbnail capture is already in flight"
    );
    let _permit = Permit;
    let deadline = Instant::now() + TASK_TIMEOUT;
    let snapshot = target.snapshot()?;
    ensure!(!snapshot.minimized, Unavailable::Minimized);
    ensure!(snapshot.visible, Unavailable::Hidden);
    // SAFETY: a validated target is queried; no activation or window change.
    let root = unsafe { GetAncestor(target.hwnd(), GA_ROOT) };
    ensure!(
        root == target.hwnd(),
        "thumbnail target must be a top-level root"
    );
    let facts = Facts::from(&snapshot);
    facts.validate_size()?;
    let source = crate::native::ProcessLease::open(snapshot.pid)?;
    let marker = Marker::new(target)?;
    let request = Request {
        facts,
        process_created: created(&source)?,
        desktop: Desktop::current()?,
        marker: marker.name.clone(),
        cookie: marker.cookie as u64,
        cancellation: 0,
        software,
    };
    request.facts.matches(target)?;
    let reply = process::capture(request, cancel, deadline)?;
    if cancel.cancelled() {
        return Ok(None);
    }
    marker.validate()?;
    ensure!(source.alive(), Unavailable::Changed);
    Facts::from(&snapshot).matches(target)?;
    match reply {
        Reply::Pixels {
            marker: returned,
            image,
        } => {
            ensure!(
                returned == marker.name,
                "thumbnail reply has another request identity"
            );
            validate_image(&image)?;
            Ok(Some(image))
        }
        Reply::Unavailable(reason) => Err(reason.into()),
        Reply::Cancelled => {
            anyhow::bail!("thumbnail worker cancelled without a cancellation request")
        }
        Reply::Failed(error) => anyhow::bail!("thumbnail worker: {error}"),
    }
}

fn validate_image(image: &Thumbnail) -> Result<()> {
    ensure!(
        image.width > 0
            && image.height > 0
            && image.width <= MAX_SIZE[0]
            && image.height <= MAX_SIZE[1],
        "invalid thumbnail output dimensions"
    );
    ensure!(
        image.png.len() >= 24 && image.png.len() <= MAX_PNG_BYTES,
        "invalid thumbnail PNG payload length"
    );
    ensure!(
        &image.png[..8] == b"\x89PNG\r\n\x1a\n" && &image.png[8..16] == b"\x00\x00\x00\x0dIHDR",
        "invalid thumbnail PNG header"
    );
    let ihdr_width = u32::from_be_bytes(image.png[16..20].try_into().unwrap());
    let ihdr_height = u32::from_be_bytes(image.png[20..24].try_into().unwrap());
    ensure!(
        ihdr_width == image.width && ihdr_height == image.height,
        "thumbnail PNG header dimensions mismatch"
    );
    Ok(())
}
fn write_packet(writer: &mut impl Write, value: &impl Serialize, maximum: usize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= maximum, "thumbnail packet exceeds its bound");
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}
fn read_packet<T: serde::de::DeserializeOwned>(
    reader: &mut impl Read,
    maximum: usize,
) -> Result<T> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    ensure!(
        length > 0 && length <= maximum,
        "invalid thumbnail packet length"
    );
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    let mut tail = [0];
    ensure!(reader.read(&mut tail)? == 0, "extra thumbnail packet data");
    Ok(serde_json::from_slice(&bytes)?)
}

/// Private same-executable child entry; no identity, socket, input or stream.
pub(crate) fn worker_main() -> Result<()> {
    worker::main()
}
