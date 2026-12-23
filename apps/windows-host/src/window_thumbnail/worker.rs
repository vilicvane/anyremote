use super::*;
use anyremote_windows_capture::{Capture, ErrorKind, Options, Target};
use anyremote_windows_control::WindowTracker;
use windows::Win32::{
    Foundation::{HWND, RECT, WAIT_FAILED, WAIT_TIMEOUT},
    Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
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
            let snapshot = target.snapshot()?;
            let origin = crate::native::capture_origin(&snapshot, size)?;
            let crop = visible_crop(&snapshot, origin, size);
            let bytes = frame.read_bgra()?;
            validate()?;
            if cancelled(cancellation) {
                return Ok(None);
            }
            return Ok(Some(shrink_crop(size, crop, &bytes)?));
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

fn visible_crop(snapshot: &WindowSnapshot, origin: [i32; 2], size: [u32; 2]) -> [u32; 4] {
    let mut bounds = RECT::default();
    // SAFETY: bounds is a writable RECT for the read-only DWM extended-frame query.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            snapshot.hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm.is_err() {
        return [0, 0, size[0], size[1]];
    }
    crop_rect(
        origin,
        size,
        [bounds.left, bounds.top, bounds.right, bounds.bottom],
    )
}

pub(super) fn crop_rect(origin: [i32; 2], size: [u32; 2], visible: [i32; 4]) -> [u32; 4] {
    let frame_right = i64::from(origin[0]) + i64::from(size[0]);
    let frame_bottom = i64::from(origin[1]) + i64::from(size[1]);
    let left = i64::from(visible[0]).clamp(i64::from(origin[0]), frame_right);
    let top = i64::from(visible[1]).clamp(i64::from(origin[1]), frame_bottom);
    let right = i64::from(visible[2]).clamp(left, frame_right);
    let bottom = i64::from(visible[3]).clamp(top, frame_bottom);
    let width = (right - left) as u32;
    let height = (bottom - top) as u32;
    if width == 0 || height == 0 {
        return [0, 0, size[0], size[1]];
    }
    [
        (left - i64::from(origin[0])) as u32,
        (top - i64::from(origin[1])) as u32,
        width,
        height,
    ]
}

#[cfg(test)]
pub(super) fn shrink(size: [u32; 2], bytes: &[u8]) -> Result<Thumbnail> {
    shrink_crop(size, [0, 0, size[0], size[1]], bytes)
}

pub(super) fn shrink_crop(size: [u32; 2], crop: [u32; 4], bytes: &[u8]) -> Result<Thumbnail> {
    let [width, height] = size;
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS,
        "invalid thumbnail source dimensions"
    );
    ensure!(
        bytes.len() == width as usize * height as usize * 4,
        "invalid thumbnail source byte length"
    );
    let [crop_x, crop_y, crop_w, crop_h] = crop;
    ensure!(
        crop_w > 0
            && crop_h > 0
            && u64::from(crop_x) + u64::from(crop_w) <= u64::from(width)
            && u64::from(crop_y) + u64::from(crop_h) <= u64::from(height),
        "invalid thumbnail crop rectangle"
    );

    let (full_w, full_h) = fit_dimensions(crop_w, crop_h, MAX_SIZE[0], MAX_SIZE[1]);
    let full_rgba = resample_bgra_to_rgba(width, crop, bytes, full_w, full_h);
    let fast_png = encode_png(full_w, full_h, &full_rgba, png::Compression::Fast)?;
    if fast_png.len() <= MAX_PNG_BYTES {
        let result = Thumbnail {
            width: full_w,
            height: full_h,
            png: fast_png,
        };
        validate_image(&result)?;
        return Ok(result);
    }

    let balanced_png = encode_png(full_w, full_h, &full_rgba, png::Compression::Default)?;
    if balanced_png.len() <= MAX_PNG_BYTES {
        let result = Thumbnail {
            width: full_w,
            height: full_h,
            png: balanced_png,
        };
        validate_image(&result)?;
        return Ok(result);
    }

    // Extreme high-entropy frames (e.g., dense noise) gracefully step down until
    // the PNG fits the bounded wire budget.
    let mut prev = (full_w, full_h);
    for [bound_w, bound_h] in [
        [480, 360],
        [360, 270],
        [256, 192],
        [192, 144],
        [128, 96],
        [64, 48],
    ] {
        let (out_w, out_h) = fit_dimensions(crop_w, crop_h, bound_w, bound_h);
        if (out_w, out_h) == prev {
            continue;
        }
        prev = (out_w, out_h);
        let rgba = resample_bgra_to_rgba(width, crop, bytes, out_w, out_h);
        let encoded = encode_png(out_w, out_h, &rgba, png::Compression::Default)?;
        if encoded.len() <= MAX_PNG_BYTES {
            let result = Thumbnail {
                width: out_w,
                height: out_h,
                png: encoded,
            };
            validate_image(&result)?;
            return Ok(result);
        }
    }

    anyhow::bail!("thumbnail PNG exceeded wire budget even after downscaling")
}

fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w, src_h);
    }
    let sw = u64::from(src_w);
    let sh = u64::from(src_h);
    let mw = u64::from(max_w);
    let mh = u64::from(max_h);
    if sw * mh >= sh * mw {
        (max_w, ((sh * mw + sw / 2) / sw).clamp(1, mh) as u32)
    } else {
        (((sw * mh + sh / 2) / sh).clamp(1, mw) as u32, max_h)
    }
}

fn lanczos2(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1e-6 {
        return 1.0;
    }
    if ax >= 2.0 {
        return 0.0;
    }
    let pi_x = std::f32::consts::PI * ax;
    let half_pi_x = 0.5 * pi_x;
    (pi_x.sin() / pi_x) * (half_pi_x.sin() / half_pi_x)
}

fn build_lanczos2_taps(src_len: u32, dst_len: u32) -> Vec<(usize, Vec<f32>)> {
    let ratio = src_len as f32 / dst_len as f32;
    let scale = ratio.max(1.0);
    let radius = 2.0 * scale;
    let max_index = (src_len - 1) as isize;

    (0..dst_len)
        .map(|dst| {
            let center = (dst as f32 + 0.5) * ratio - 0.5;
            let start = ((center - radius).floor() as isize).clamp(0, max_index);
            let end = ((center + radius).ceil() as isize).clamp(start, max_index);
            let mut weights = Vec::with_capacity((end - start + 1) as usize);
            let mut sum = 0.0_f32;
            for src in start..=end {
                let w = lanczos2((src as f32 - center) / scale);
                weights.push(w);
                sum += w;
            }
            if sum.abs() > 1e-6 {
                let inv = 1.0 / sum;
                for w in &mut weights {
                    *w *= inv;
                }
                (start as usize, weights)
            } else {
                let nearest = center.round().clamp(0.0, max_index as f32) as usize;
                (nearest, vec![1.0])
            }
        })
        .collect()
}

/// Resamples premultiplied BGRA8 source pixels inside `crop` into straight RGBA8
/// using a separable Lanczos2 filter, preserving solid colors and clean UI edges.
fn resample_bgra_to_rgba(
    frame_width: u32,
    crop: [u32; 4],
    bytes: &[u8],
    out_w: u32,
    out_h: u32,
) -> Vec<u8> {
    let [crop_x, crop_y, crop_w, crop_h] = crop;
    let stride = frame_width as usize;

    if out_w == crop_w && out_h == crop_h {
        let mut rgba = Vec::with_capacity(out_w as usize * out_h as usize * 4);
        for y in 0..crop_h as usize {
            let row_start = ((crop_y as usize + y) * stride + crop_x as usize) * 4;
            let row = &bytes[row_start..row_start + crop_w as usize * 4];
            for pixel in row.chunks_exact(4) {
                rgba.extend_from_slice(&unpremultiply_bgra(
                    f32::from(pixel[0]),
                    f32::from(pixel[1]),
                    f32::from(pixel[2]),
                    f32::from(pixel[3]),
                ));
            }
        }
        return rgba;
    }

    let h_taps = build_lanczos2_taps(crop_w, out_w);
    let v_taps = build_lanczos2_taps(crop_h, out_h);

    let mut horiz = vec![[0.0_f32; 4]; crop_h as usize * out_w as usize];
    for y in 0..crop_h as usize {
        let src_row_base = ((crop_y as usize + y) * stride + crop_x as usize) * 4;
        let dst_row = &mut horiz[y * out_w as usize..(y + 1) * out_w as usize];
        for (dst_pixel, (start, weights)) in dst_row.iter_mut().zip(&h_taps) {
            let mut acc = [0.0_f32; 4];
            let mut offset = src_row_base + *start * 4;
            for &w in weights {
                acc[0] += f32::from(bytes[offset]) * w;
                acc[1] += f32::from(bytes[offset + 1]) * w;
                acc[2] += f32::from(bytes[offset + 2]) * w;
                acc[3] += f32::from(bytes[offset + 3]) * w;
                offset += 4;
            }
            *dst_pixel = acc;
        }
    }

    let mut rgba = Vec::with_capacity(out_w as usize * out_h as usize * 4);
    let out_w_usize = out_w as usize;
    for (start_y, weights) in &v_taps {
        for x in 0..out_w_usize {
            let mut acc = [0.0_f32; 4];
            for (dy, &w) in weights.iter().enumerate() {
                let src = horiz[(*start_y + dy) * out_w_usize + x];
                acc[0] += src[0] * w;
                acc[1] += src[1] * w;
                acc[2] += src[2] * w;
                acc[3] += src[3] * w;
            }
            rgba.extend_from_slice(&unpremultiply_bgra(acc[0], acc[1], acc[2], acc[3]));
        }
    }
    rgba
}

#[inline]
fn unpremultiply_bgra(b: f32, g: f32, r: f32, a: f32) -> [u8; 4] {
    let clamped_a = a.clamp(0.0, 255.0);
    let alpha = clamped_a.round() as u8;
    if alpha == 0 || clamped_a < 0.5 {
        return [0, 0, 0, 0];
    }
    let scale = 255.0 / clamped_a;
    let convert = |c: f32| (c.clamp(0.0, clamped_a) * scale).round().clamp(0.0, 255.0) as u8;
    [convert(r), convert(g), convert(b), alpha]
}

fn encode_png(
    width: u32,
    height: u32,
    rgba: &[u8],
    compression: png::Compression,
) -> Result<Vec<u8>> {
    let opaque = rgba.chunks_exact(4).all(|p| p[3] == 255);
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(compression);
    encoder.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    if opaque {
        encoder.set_color(png::ColorType::Rgb);
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for pixel in rgba.chunks_exact(4) {
            rgb.extend_from_slice(&pixel[..3]);
        }
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgb)?;
        writer.finish()?;
    } else {
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)?;
        writer.finish()?;
    }
    Ok(out)
}
