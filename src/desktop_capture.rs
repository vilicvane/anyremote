//! Desktop screenshot evidence on the caller's current desktop.
//! The caller must select the intended session/desktop before creating D3D objects.
//! This module does not change desktops, elevate, or inject input.

use std::{
    fs,
    io::BufWriter,
    mem::size_of,
    path::Path,
    ptr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{HMODULE, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::DXGI_FORMAT_B8G8R8A8_UNORM, CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND,
                DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
                IDXGIOutput1, IDXGIOutputDuplication,
            },
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
                CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP,
                HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
            },
        },
    },
    core::Interface,
};

const ACQUIRE_TIMEOUT_MS: u32 = 2_000;

/// Capture each attached output, saving backend-specific PNGs without overwriting.
///
/// Per-output failures remain in the returned report, including the zero-success
/// case. `captured_outputs` counts outputs with a nonuniform image, not verified
/// dialog contents. Black/constant images are saved for diagnosis but never count.
/// The timeout bounds the entire wait for a desktop present per DXGI output, not
/// GPU readback or PNG encoding. DXGI PNGs retain raw surface orientation; GDI
/// fallback PNGs use desktop orientation. Hardware cursors are not composited.
pub fn capture_pngs(out: &Path) -> Result<Value> {
    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let state = crate::session::snapshot();
    let expected_desktop = state["thread_desktop"]["name"]
        .as_str()
        .context("cannot identify the capture thread's desktop")?
        .to_owned();
    let desktop_before = verify_desktop(&expected_desktop)?;
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("create DXGI 1 factory on selected desktop")?;
    let began = Instant::now();
    let mut outputs = Vec::new();
    let mut enumeration_errors = Vec::new();
    let mut attached_outputs = 0_u32;
    let mut captured_outputs = 0_u32;
    let mut adapter_index = 0_u32;

    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => {
                enumeration_errors.push(json!({
                    "stage": "EnumAdapters1", "adapter_index": adapter_index,
                    "error": error_json(&anyhow!(error)),
                }));
                break;
            }
        };
        let adapter_description = match unsafe { adapter.GetDesc1() } {
            Ok(desc) => json!({
                "description": wide_string(&desc.Description),
                "vendor_id": desc.VendorId,
                "device_id": desc.DeviceId,
                "flags": desc.Flags,
                "luid": {"low": desc.AdapterLuid.LowPart, "high": desc.AdapterLuid.HighPart},
            }),
            Err(error) => json!({"error": error_json(&anyhow!(error))}),
        };
        // Initialize only when an attached output exists, and share its device
        // among that adapter's outputs. UNKNOWN is required with an explicit adapter.
        let mut device: Option<Result<(ID3D11Device, ID3D11DeviceContext)>> = None;
        let mut output_index = 0_u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => {
                    enumeration_errors.push(json!({
                        "stage": "EnumOutputs", "adapter_index": adapter_index,
                        "output_index": output_index, "error": error_json(&anyhow!(error)),
                    }));
                    break;
                }
            };
            let mut record = json!({
                "adapter_index": adapter_index,
                "adapter": adapter_description,
                "output_index": output_index,
            });
            match unsafe { output.GetDesc() } {
                Err(error) => {
                    record["status"] = json!("failed");
                    record["error"] = error_json(&anyhow!(error).context("get output description"));
                }
                Ok(desc) => {
                    let rect = desc.DesktopCoordinates;
                    record["device_name"] = json!(wide_string(&desc.DeviceName));
                    record["attached_to_desktop"] = json!(desc.AttachedToDesktop.as_bool());
                    record["desktop_coordinates"] =
                        json!([rect.left, rect.top, rect.right, rect.bottom]);
                    record["rotation"] = json!({
                        "value": desc.Rotation.0,
                        "name": match desc.Rotation.0 {
                            0 => "unspecified", 1 => "identity", 2 => "rotate90",
                            3 => "rotate180", 4 => "rotate270", _ => "unknown",
                        },
                    });
                    if !desc.AttachedToDesktop.as_bool() {
                        record["status"] = json!("skipped_detached");
                    } else {
                        let screen_index = attached_outputs;
                        attached_outputs += 1;
                        record["screen_index"] = json!(screen_index);
                        let pair = device.get_or_insert_with(|| create_device(&adapter));
                        let dxgi_path = out.join(format!("screen-{screen_index}-dxgi.png"));
                        let dxgi = match pair {
                            Err(error) => json!({"backend":"dxgi", "status":"failed",
                                "usable_pixels":false, "error":error_json(error)}),
                            Ok((device, context)) => capture_output(
                                &output,
                                device,
                                context,
                                &dxgi_path,
                                &expected_desktop,
                            ),
                        };
                        let mut attempts = vec![dxgi];
                        if attempts[0]["usable_pixels"] != true {
                            let gdi_path = out.join(format!("screen-{screen_index}-gdi.png"));
                            let gdi = match capture_gdi(rect, &gdi_path, &expected_desktop) {
                                Ok(frame) => frame,
                                Err(error) => json!({"backend":"gdi_bitblt", "status":"failed",
                                    "usable_pixels":false, "error":error_json(&error)}),
                            };
                            attempts.push(gdi);
                        }
                        if let Some(capture) = attempts
                            .iter()
                            .find(|attempt| attempt["usable_pixels"] == true)
                        {
                            record["status"] = json!("captured_nonuniform");
                            record["capture"] = capture.clone();
                            captured_outputs += 1;
                        } else {
                            record["status"] = json!("no_usable_pixels");
                        }
                        record["attempts"] = json!(attempts);
                    }
                }
            }
            outputs.push(record);
            output_index += 1;
        }
        adapter_index += 1;
    }

    Ok(json!({
        "method": "DXGI Desktop Duplication with GDI BitBlt fallback on caller-selected desktop",
        "expected_desktop": expected_desktop,
        "desktop_before": desktop_before,
        "elapsed_ms": began.elapsed().as_millis(),
        "acquire_timeout_ms_per_output": ACQUIRE_TIMEOUT_MS,
        "attached_outputs": attached_outputs,
        "captured_outputs": captured_outputs,
        "content_validation": "Nonuniform pixels only; manually verify that the intended UAC prompt is visible",
        "outputs": outputs,
        "enumeration_errors": enumeration_errors,
    }))
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter: IDXGIAdapter = adapter.cast().context("query D3D adapter")?;
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            Some(&adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .context("create D3D11 device on output's adapter")?;
    Ok((
        device.context("D3D11CreateDevice returned no device")?,
        context.context("D3D11CreateDevice returned no context")?,
    ))
}

fn capture_output(
    output: &IDXGIOutput,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    path: &Path,
    expected_desktop: &str,
) -> Value {
    let began = Instant::now();
    let mut diagnostics = json!({"acquired_frames":0,"frames_without_desktop_present":0});
    let result = (|| -> Result<Value> {
        diagnostics["desktop_before"] = verify_desktop(expected_desktop)?;
        let output1: IDXGIOutput1 = output.cast().context("query IDXGIOutput1")?;
        let duplication = unsafe { output1.DuplicateOutput(device) }
            .context("DuplicateOutput (secure desktop requires appropriate SYSTEM context)")?;
        let wait_started = Instant::now();
        let deadline = wait_started + Duration::from_millis(u64::from(ACQUIRE_TIMEOUT_MS));
        let mut acquired = 0_u32;
        let mut no_present = 0_u32;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Millisecond floor ensures multiple pointer updates cannot extend
            // the budget by requesting another full 2000 ms wait each time.
            let timeout = remaining.as_millis().min(u128::from(ACQUIRE_TIMEOUT_MS)) as u32;
            ensure!(
                timeout > 0,
                "no desktop present within {ACQUIRE_TIMEOUT_MS} ms; skipped {no_present} frames without a desktop present"
            );
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            unsafe { duplication.AcquireNextFrame(timeout, &mut info, &mut resource) }
                .context("AcquireNextFrame while waiting for a desktop present")?;
            let frame = AcquiredFrame {
                duplication: &duplication,
                released: false,
            };
            acquired += 1;
            diagnostics["acquired_frames"] = json!(acquired);
            diagnostics["last_frame_info"] = frame_info(&info);
            verify_desktop(expected_desktop)?;
            if !has_desktop_present(&info) {
                // A pointer-only initial frame is not evidence that a desktop
                // image was delivered. Its surface can be all zeroes.
                no_present += 1;
                diagnostics["frames_without_desktop_present"] = json!(no_present);
                drop(resource);
                frame
                    .release()
                    .context("release frame without desktop present")?;
                continue;
            }
            let present_wait_ms = wait_started.elapsed().as_secs_f64() * 1_000.0;
            let resource = resource.context("AcquireNextFrame returned no desktop resource")?;
            let texture: ID3D11Texture2D = resource.cast().context("query desktop texture")?;
            let (width, height, rgb) = read_pixels(device, context, &texture)?;
            drop(texture);
            drop(resource);
            frame.release().context("release acquired desktop frame")?;
            diagnostics["desktop_after_pixels"] = verify_desktop(expected_desktop)?;
            let mut image = save_evidence(path, width, height, &rgb, expected_desktop)?;
            image["png_orientation"] = json!("raw_unrotated_dxgi_surface");
            image["frame_info"] = frame_info(&info);
            image["desktop_present_wait_ms"] = json!(present_wait_ms);
            return Ok(image);
        }
    })();
    let mut report = match result {
        Ok(image) => image,
        Err(error) => json!({"status":"failed","usable_pixels":false,"error":error_json(&error)}),
    };
    report["backend"] = json!("dxgi");
    report["diagnostics"] = diagnostics;
    report["capture_and_save_ms"] = json!(began.elapsed().as_secs_f64() * 1_000.0);
    report
}

fn has_desktop_present(info: &DXGI_OUTDUPL_FRAME_INFO) -> bool {
    // Microsoft documents LastPresentTime/AccumulatedFrames as zero for
    // pointer-only updates. Neither API success nor cursor motion proves pixels.
    info.LastPresentTime > 0 && info.AccumulatedFrames > 0
}

fn frame_info(info: &DXGI_OUTDUPL_FRAME_INFO) -> Value {
    json!({
        "accumulated_frames": info.AccumulatedFrames,
        "last_present_time_qpc": info.LastPresentTime,
        "last_mouse_update_time_qpc": info.LastMouseUpdateTime,
        "total_metadata_buffer_bytes": info.TotalMetadataBufferSize,
        "protected_content_masked_out": info.ProtectedContentMaskedOut.as_bool(),
        "rects_coalesced": info.RectsCoalesced.as_bool(),
        "pointer": {
            "separate_visible": info.PointerPosition.Visible.as_bool(),
            "position": [info.PointerPosition.Position.x, info.PointerPosition.Position.y],
            "shape_buffer_bytes": info.PointerShapeBufferSize,
            "separate_cursor_composited": false,
        },
    })
}

fn capture_gdi(rect: RECT, path: &Path, expected_desktop: &str) -> Result<Value> {
    let began = Instant::now();
    let desktop_before = verify_desktop(expected_desktop)?;
    let width = rect
        .right
        .checked_sub(rect.left)
        .context("GDI width overflow")?;
    let height = rect
        .bottom
        .checked_sub(rect.top)
        .context("GDI height overflow")?;
    ensure!(width > 0 && height > 0, "GDI desktop bounds have zero size");
    let row_bytes = (width as usize)
        .checked_mul(4)
        .context("GDI row overflow")?;
    let bytes = row_bytes
        .checked_mul(height as usize)
        .context("GDI image size overflow")?;
    ensure!(
        bytes <= isize::MAX as usize,
        "GDI image exceeds pointer range"
    );
    unsafe {
        let screen = ScreenDc(GetDC(None));
        ensure!(
            !screen.0.0.is_null(),
            "GetDC(NULL) failed: {}",
            windows::core::Error::from_thread()
        );
        let memory = MemoryDc(CreateCompatibleDC(Some(screen.0)));
        ensure!(
            !memory.0.0.is_null(),
            "CreateCompatibleDC failed: {}",
            windows::core::Error::from_thread()
        );
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = ptr::null_mut();
        let bitmap = OwnedBitmap(
            CreateDIBSection(Some(screen.0), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("create GDI top-down desktop DIB")?,
        );
        ensure!(!bits.is_null(), "CreateDIBSection returned null pixels");
        let previous = SelectObject(memory.0, HGDIOBJ(bitmap.0.0));
        ensure!(
            !previous.0.is_null() && previous.0 as isize != -1,
            "SelectObject failed"
        );
        let _selection = SelectedBitmap {
            dc: memory.0,
            previous,
        };
        BitBlt(
            memory.0,
            0,
            0,
            width,
            height,
            Some(screen.0),
            rect.left,
            rect.top,
            SRCCOPY | CAPTUREBLT,
        )
        .context("BitBlt selected desktop output")?;
        ensure!(GdiFlush().as_bool(), "GdiFlush failed");
        let desktop_after_pixels = verify_desktop(expected_desktop)?;
        // GdiFlush is required before reading CreateDIBSection memory after
        // GDI drawing. All handles and the selection remain alive here.
        let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), bytes);
        let mut rgb = Vec::new();
        rgb.try_reserve_exact(bytes / 4 * 3)
            .context("allocate GDI RGB image")?;
        for pixel in bgra.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        let mut report = save_evidence(path, width as u32, height as u32, &rgb, expected_desktop)?;
        report["backend"] = json!("gdi_bitblt");
        report["desktop_before"] = desktop_before;
        report["desktop_after_pixels"] = desktop_after_pixels;
        report["png_orientation"] = json!("desktop_coordinates_top_down");
        report["capture_and_save_ms"] = json!(began.elapsed().as_secs_f64() * 1_000.0);
        Ok(report)
    }
}

fn save_evidence(
    path: &Path,
    width: u32,
    height: u32,
    rgb: &[u8],
    expected_desktop: &str,
) -> Result<Value> {
    let stats = pixel_statistics(rgb)?;
    // Do not save a screenshot if the observed input desktop has changed since
    // this sequence began. These checks are not an atomic desktop-switch lock.
    verify_desktop(expected_desktop)?;
    let file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create evidence PNG {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().context("write desktop PNG header")?;
    writer
        .write_image_data(rgb)
        .context("write desktop PNG pixels")?;
    writer.finish().context("finish desktop PNG")?;

    let usable = stats["nonuniform"] == true;
    Ok(json!({
        "file": path.file_name().map(|name| name.to_string_lossy().into_owned()),
        "status": if usable { "nonuniform_image" } else { "unusable_uniform_image" },
        "usable_pixels": usable,
        "pixel_statistics": stats,
        "width": width, "height": height,
        "pixels": u64::from(width) * u64::from(height),
        "png_bytes": fs::metadata(path)?.len(),
        "png_channels": "RGB; desktop alpha discarded",
        "frame_count": 1,
    }))
}

fn verify_desktop(expected: &str) -> Result<Value> {
    let snapshot = crate::session::snapshot();
    let thread = &snapshot["thread_desktop"];
    let input = &snapshot["input_desktop"];
    ensure!(
        thread["name"].as_str() == Some(expected),
        "capture thread desktop changed or is unknown: expected {expected}, observed {thread}"
    );
    ensure!(
        input["opened"] == true && input["name"].as_str() == Some(expected),
        "input desktop changed or is inaccessible: expected {expected}, observed {input}; pixels discarded"
    );
    Ok(json!({"thread_desktop":thread, "input_desktop":input}))
}

fn pixel_statistics(rgb: &[u8]) -> Result<Value> {
    ensure!(
        !rgb.is_empty() && rgb.len().is_multiple_of(3),
        "invalid RGB pixel buffer"
    );
    let first = &rgb[..3];
    let mut non_black = 0_u64;
    let mut different_from_first = 0_u64;
    let mut near_black = 0_u64;
    let mut minimum = [255_u8; 3];
    let mut maximum = [0_u8; 3];
    for pixel in rgb.as_chunks::<3>().0 {
        non_black += u64::from(pixel.iter().any(|&channel| channel != 0));
        near_black += u64::from(pixel.iter().all(|&channel| channel <= 3));
        different_from_first += u64::from(pixel != first);
        for channel in 0..3 {
            minimum[channel] = minimum[channel].min(pixel[channel]);
            maximum[channel] = maximum[channel].max(pixel[channel]);
        }
    }
    Ok(json!({
        "inspected_pixels": rgb.len()/3,
        "all_black": non_black == 0,
        "non_black_pixels": non_black,
        "near_black_pixels_rgb_at_most_3": near_black,
        "nonuniform": different_from_first > 0,
        "pixels_different_from_first": different_from_first,
        "first_pixel_rgb": first,
        "minimum_rgb": minimum,
        "maximum_rgb": maximum,
    }))
}

fn read_pixels(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) -> Result<(u32, u32, Vec<u8>)> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    ensure!(
        desc.Width > 0 && desc.Height > 0,
        "desktop texture has zero size"
    );
    ensure!(
        desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
        "unexpected desktop format {:?}",
        desc.Format
    );
    ensure!(
        desc.SampleDesc.Count == 1 && desc.ArraySize == 1 && desc.MipLevels == 1,
        "unexpected desktop texture layout"
    );
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .context("create desktop CPU staging texture")?;
    let staging = staging.context("CreateTexture2D returned no staging texture")?;
    unsafe { context.CopyResource(&staging, texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .context("map desktop staging pixels")?;
    let _mapping = MappedTexture {
        context,
        texture: &staging,
    };
    ensure!(
        !mapped.pData.is_null(),
        "Map returned a null desktop pixel pointer"
    );
    let source_row_bytes = (desc.Width as usize)
        .checked_mul(4)
        .context("desktop row overflow")?;
    ensure!(
        mapped.RowPitch as usize >= source_row_bytes,
        "desktop row pitch is undersized"
    );
    let row_bytes = (desc.Width as usize)
        .checked_mul(3)
        .context("RGB row overflow")?;
    let bytes = row_bytes
        .checked_mul(desc.Height as usize)
        .context("desktop image size overflow")?;
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(bytes)
        .context("allocate desktop RGB image")?;
    rgb.resize(bytes, 0);
    for y in 0..desc.Height as usize {
        // The mapped allocation is valid until the guard unmaps. RowPitch may
        // include GPU padding, which must not be copied into the PNG.
        let source = unsafe { mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize) };
        for x in 0..desc.Width as usize {
            let target = y * row_bytes + x * 3;
            unsafe {
                rgb[target] = ptr::read(source.add(x * 4 + 2));
                rgb[target + 1] = ptr::read(source.add(x * 4 + 1));
                rgb[target + 2] = ptr::read(source.add(x * 4));
            }
        }
    }
    Ok((desc.Width, desc.Height, rgb))
}

struct AcquiredFrame<'a> {
    duplication: &'a IDXGIOutputDuplication,
    released: bool,
}

impl AcquiredFrame<'_> {
    fn release(mut self) -> windows::core::Result<()> {
        let result = unsafe { self.duplication.ReleaseFrame() };
        self.released = true;
        result
    }
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = unsafe { self.duplication.ReleaseFrame() };
        }
    }
}

struct MappedTexture<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

struct ScreenDc(HDC);
impl Drop for ScreenDc {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                ReleaseDC(None, self.0);
            };
        }
    }
}

struct MemoryDc(HDC);
impl Drop for MemoryDc {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

struct OwnedBitmap(HBITMAP);
impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
    }
}

struct SelectedBitmap {
    dc: HDC,
    previous: HGDIOBJ,
}
impl Drop for SelectedBitmap {
    fn drop(&mut self) {
        unsafe { SelectObject(self.dc, self.previous) };
    }
}

fn wide_string(text: &[u16]) -> String {
    let end = text
        .iter()
        .position(|&character| character == 0)
        .unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

fn error_json(error: &anyhow::Error) -> Value {
    let hresult = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<windows::core::Error>()
            .map(|error| format!("0x{:08X}", error.code().0 as u32))
    });
    json!({"message": format!("{error:#}"), "hresult": hresult})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_only_initial_frame_is_not_a_desktop_present() {
        let pointer_only = DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: 123,
            PointerShapeBufferSize: 4096,
            ..Default::default()
        };
        assert!(!has_desktop_present(&pointer_only));
        let desktop_present = DXGI_OUTDUPL_FRAME_INFO {
            LastPresentTime: 456,
            AccumulatedFrames: 1,
            ..pointer_only
        };
        assert!(has_desktop_present(&desktop_present));
    }

    #[test]
    fn black_and_constant_images_do_not_count_as_usable_pixels() {
        for channel in [0_u8, 1, 127, 255] {
            let pixels = vec![channel; 90];
            let stats = pixel_statistics(&pixels).unwrap();
            assert_eq!(stats["nonuniform"], false);
            assert_eq!(stats["all_black"], channel == 0);
            assert_eq!(stats["inspected_pixels"], 30);
        }
    }

    #[test]
    fn pixel_checks_include_the_last_pixel_and_individual_channels() {
        let mut pixels = vec![0_u8; 30];
        pixels[28] = 200;
        let stats = pixel_statistics(&pixels).unwrap();
        assert_eq!(stats["all_black"], false);
        assert_eq!(stats["nonuniform"], true);
        assert_eq!(stats["non_black_pixels"], 1);
        assert_eq!(stats["pixels_different_from_first"], 1);
        assert_eq!(stats["maximum_rgb"], json!([0, 200, 0]));
    }
}
