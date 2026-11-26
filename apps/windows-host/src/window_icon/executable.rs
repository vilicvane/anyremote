//! Read the default icon resource of the selected local executable.
use super::{Icon, MAX_EDGE, extract_file, rasterize};
use crate::local_executable::Image;
use anyhow::{Result, ensure};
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
    Ok(extract_file(&image.wide, edge).and_then(|icon| rasterize(&icon, edge).ok().flatten()))
}

#[cfg(test)]
mod tests;
