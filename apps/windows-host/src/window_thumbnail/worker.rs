use super::*;
use anyremote_windows_capture::{Capture, ErrorKind, Options, Target};
use anyremote_windows_control::WindowTracker;
use windows::Win32::{
    Foundation::{HWND, WAIT_FAILED, WAIT_TIMEOUT},
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT,
    },
};

pub(super) fn main() -> Result<()> {
    let request: Request = read_packet(&mut std::io::stdin().lock(), MAX_REQUEST)?;
    validate_request(&request)?;
    ensure!(
        request.cancellation != 0,
        "thumbnail cancellation handle is missing"
    );
    // SAFETY: the parent duplicated this synchronization-only event into this
    // same-executable process. It is owned here and never re-used after close.
    let cancellation =
        unsafe { OwnedHandle::from_raw_handle(request.cancellation as usize as *mut _) };
    let result = capture(&request, HANDLE(cancellation.as_raw_handle()));
    // `capture` has returned and dropped every WGC/GPU object before any reply
    // is written. The parent additionally requires this process's real exit.
    let reply = match result {
        Ok(Some(image)) => Reply::Pixels {
            marker: request.marker,
            image,
        },
        Ok(None) => Reply::Cancelled,
        Err(error) => match error.downcast_ref::<Unavailable>() {
            Some(reason) => Reply::Unavailable(reason.clone()),
            None => Reply::Failed(format!("{error:#}").chars().take(2048).collect()),
        },
    };
    write_packet(&mut std::io::stdout().lock(), &reply, MAX_REPLY)
}

fn validate_request(request: &Request) -> Result<()> {
    ensure!(
        request.facts.hwnd != 0 && request.facts.pid != 0 && request.facts.thread != 0,
        "missing thumbnail target identity"
    );
    ensure!(
        request.cookie != 0 && request.cookie <= usize::MAX as u64,
        "invalid thumbnail lifetime cookie"
    );
    let suffix = request
        .marker
        .strip_prefix(MARKER_PREFIX)
        .context("invalid thumbnail marker prefix")?;
    ensure!(
        suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid thumbnail marker nonce"
    );
    request.facts.validate_size()?;
    ensure!(request.facts.visible, Unavailable::Hidden);
    ensure!(!request.facts.minimized, Unavailable::Minimized);
    ensure!(
        Desktop::current()? == request.desktop,
        "thumbnail child is on another Windows desktop/session"
    );
    let mut source_session = 0;
    // SAFETY: read-only lookup of the request's source process session.
    unsafe { ProcessIdToSessionId(request.facts.pid, &mut source_session) }?;
    ensure!(
        source_session == request.desktop.session,
        "thumbnail target is in another Windows session"
    );
    Ok(())
}

fn cancelled(handle: HANDLE) -> bool {
    // SAFETY: the caller retains the duplicated event for the entire operation.
    unsafe { WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 }
}

fn capture(request: &Request, cancellation: HANDLE) -> Result<Option<Thumbnail>> {
    if cancelled(cancellation) {
        return Ok(None);
    }
    let _apartment = crate::native::Apartment::new()?;
    let _pixels = crate::native::PhysicalPixels::new()?;
    let process = crate::native::ProcessLease::open(request.facts.pid)?;
    ensure!(
        process.alive() && created(&process)? == request.process_created,
        Unavailable::Changed
    );
    let tracker = WindowTracker::new()?;
    let target = tracker.track_read_only(HWND(request.facts.hwnd as usize as *mut _))?;
    let name = request
        .marker
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let validate = || -> Result<()> {
        request.facts.matches(&target)?;
        validate_marker(target.hwnd(), &name, request.cookie as usize)?;
        ensure!(process.alive(), Unavailable::Changed);
        Ok(())
    };
    validate()?;
    if cancelled(cancellation) {
        return Ok(None);
    }
    // SAFETY: a private auto-reset frame wake, never used for input or authority.
    let frame_event = unsafe { CreateEventW(None, false, false, None) }?;
    // SAFETY: the newly created event has exactly one RAII ownership transfer.
    let frame_event = Arc::new(unsafe { OwnedHandle::from_raw_handle(frame_event.0) });
    let callback_event = frame_event.clone();
    let options = Options {
        cursor: false,
        include_secondary_windows: false,
        max_fps: 30,
        allow_software: false,
    };
    let device = anyremote_windows_graphics::Device::new(if request.software {
        anyremote_windows_graphics::DevicePolicy::Warp
    } else {
        anyremote_windows_graphics::DevicePolicy::Hardware
    })?;
    if cancelled(cancellation) {
        return Ok(None);
    }
    let mut capture =
        Capture::start_with_device(device, Target::Window(target.hwnd()), options, move || {
            // SAFETY: the callback's Arc retains its event even during capture Drop.
            let _ = unsafe { SetEvent(HANDLE(callback_event.as_raw_handle())) };
        })
        .map_err(classify_capture)?;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        if cancelled(cancellation) {
            return Ok(None);
        }
        validate()?;
        if let Some(frame) = capture.try_frame().map_err(classify_capture)? {
            let size = frame.size();
            ensure!(
                size.into_iter().all(|n| n > 0 && n <= 8192)
                    && u64::from(size[0]) * u64::from(size[1]) <= MAX_SOURCE_PIXELS,
                "thumbnail frame exceeds source limit"
            );
            // DWM can omit the invisible resize border. Use the same native
            // extent verification as the window stream, without its mappings.
            crate::native::capture_origin(&target.snapshot()?, size)?;
            let bytes = frame.read_bgra()?;
            validate()?;
            if cancelled(cancellation) {
                return Ok(None);
            }
            return Ok(Some(shrink(size, &bytes)?));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), Unavailable::NoFrame);
        // SAFETY: both event handles remain live, and only this capture thread's
        // messages are pumped. The outer process supervisor bounds native stalls.
        let waited = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[cancellation, HANDLE(frame_event.as_raw_handle())]),
                remaining.as_millis().max(1) as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if waited == WAIT_FAILED {
            return Err(windows::core::Error::from_thread().into());
        }
        if waited == WAIT_TIMEOUT {
            return Err(Unavailable::NoFrame.into());
        }
        // SAFETY: dispatch a bounded batch on the owning WGC thread so source
        // closure and WinRT messages cannot starve the deadline or cancellation.
        unsafe {
            let mut message = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                DispatchMessageW(&message);
            }
        }
    }
}

fn classify_capture(error: anyremote_windows_capture::Error) -> anyhow::Error {
    if error.kind() == ErrorKind::SourceClosed {
        return Unavailable::Changed.into();
    }
    if error.hresult() == Some(0x8007_0005_u32 as i32) {
        return Unavailable::Policy.into();
    }
    error.into()
}

pub(super) fn shrink(size: [u32; 2], bytes: &[u8]) -> Result<Thumbnail> {
    let [width, height] = size;
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS,
        "invalid thumbnail source dimensions"
    );
    ensure!(
        bytes.len() == width as usize * height as usize * 4,
        "invalid thumbnail source byte length"
    );
    let (out_width, out_height) = if width <= MAX_SIZE[0] && height <= MAX_SIZE[1] {
        (width, height)
    } else if u64::from(width) * u64::from(MAX_SIZE[1])
        >= u64::from(height) * u64::from(MAX_SIZE[0])
    {
        (
            MAX_SIZE[0],
            (u64::from(height) * u64::from(MAX_SIZE[0]) / u64::from(width)).max(1) as u32,
        )
    } else {
        (
            (u64::from(width) * u64::from(MAX_SIZE[1]) / u64::from(height)).max(1) as u32,
            MAX_SIZE[1],
        )
    };
    let mut rgba = Vec::with_capacity(out_width as usize * out_height as usize * 4);
    // Disjoint box averages visit each source texel at most once. WGC pixels are
    // premultiplied BGRA; average that representation, then unpremultiply once
    // into the catalog's explicitly straight RGBA output. Transparent RGB is 0.
    for y in 0..out_height {
        let top = u64::from(y) * u64::from(height) / u64::from(out_height);
        let bottom = u64::from(y + 1) * u64::from(height) / u64::from(out_height);
        for x in 0..out_width {
            let left = u64::from(x) * u64::from(width) / u64::from(out_width);
            let right = u64::from(x + 1) * u64::from(width) / u64::from(out_width);
            let mut sums = [0_u64; 4];
            for sy in top..bottom {
                for sx in left..right {
                    let index = (sy as usize * width as usize + sx as usize) * 4;
                    for channel in 0..4 {
                        sums[channel] += u64::from(bytes[index + channel]);
                    }
                }
            }
            let samples = (bottom - top) * (right - left);
            let alpha = ((sums[3] + samples / 2) / samples) as u8;
            let channel = |index: usize| {
                (sums[index] * 255 + sums[3] / 2)
                    .checked_div(sums[3])
                    .unwrap_or(0)
                    .min(255) as u8
            };
            rgba.extend_from_slice(&[channel(2), channel(1), channel(0), alpha]);
        }
    }
    let result = Thumbnail {
        width: out_width,
        height: out_height,
        rgba,
    };
    validate_image(&result)?;
    Ok(result)
}
