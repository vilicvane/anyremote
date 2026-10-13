//! Synthetic conversion check: no window, capture, codec or network.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_graphics::{ColorConverter, Device, DevicePolicy, PixelFormat};
    let policy = match std::env::args().nth(1).as_deref() {
        None | Some("hardware") => DevicePolicy::Hardware,
        Some("warp") => DevicePolicy::Warp,
        _ => return Err("usage: convert [hardware|warp]".into()),
    };
    let device = Device::new(policy)?;
    let converter = ColorConverter::new(device.clone())?;
    let pixels = [32, 128, 220, 255].repeat(17 * 19);
    let input = device.upload(PixelFormat::Bgra8, [17, 19], &pixels, 17 * 4)?;
    let nv12 = converter.to_nv12(&input, [18, 20])?;
    let restored = converter.to_bgra(&nv12)?.crop([0, 0], input.size())?;
    let bytes = restored.readback()?;
    let maximum_error = pixels
        .iter()
        .zip(&bytes)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    if maximum_error > 3 {
        return Err(format!("unexpected BT.709 roundtrip error: {maximum_error}").into());
    }
    let alpha = converter.extract_alpha(&restored)?;
    if !converter.is_opaque(&alpha)? {
        return Err("opaque source lost alpha".into());
    }
    println!(
        "{:?}: {:?} BGRA -> {:?} NV12 -> {:?} BGRA; max component error={maximum_error}, alpha=opaque",
        device.kind(),
        input.size(),
        nv12.size(),
        restored.size()
    );
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
