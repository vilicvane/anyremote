//! Read the default icon resource of the selected local executable.
use super::{Icon, MAX_EDGE, extract_file, rasterize, read_shell_file_icon_wide};
use crate::local_executable::Image;
use anyhow::{Context, Result, ensure};
use std::path::Path;

const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn read_executable(path: &Path, edge: u32) -> Result<Option<Icon>> {
    ensure!(
        (1..=MAX_EDGE).contains(&edge),
        "icon edge outside supported range"
    );
    let Ok(image) = Image::open(path) else {
        return Ok(None);
    };
    if image.length > MAX_IMAGE_BYTES {
        return Ok(None);
    }
    if let Ok(icon) = resource_pixels_from_image(&image, edge) {
        return Ok(Some(icon));
    }
    read_shell_file_icon_wide(&image.wide, edge)
}

#[cfg(test)]
fn resource_pixels(path: &Path, edge: u32) -> Result<Icon> {
    let image = Image::open(path)?;
    ensure!(
        image.length <= MAX_IMAGE_BYTES,
        "image exceeds icon read limit"
    );
    resource_pixels_from_image(&image, edge)
}

fn resource_pixels_from_image(image: &Image, edge: u32) -> Result<Icon> {
    let icon =
        extract_file(&image.wide, edge).context("no native icon from executable resource")?;
    rasterize(&icon, edge)?.context("icon has no straight RGBA representation")
}

#[cfg(test)]
mod tests;
