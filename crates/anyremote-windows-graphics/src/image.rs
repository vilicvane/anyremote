use crate::{
    Device, Error, ErrorKind,
    device::PooledTexture,
    error::{NativeResult, output},
};
use std::sync::Arc;
use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};

/// Supported, unambiguous texture storage formats. Color conversion is explicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Unsigned normalized BGRA, one byte per component. Alpha interpretation
    /// is chosen explicitly by the caller's alpha operation.
    Bgra8,
    /// A single unsigned normalized byte per pixel, suitable for alpha.
    R8,
    /// 8-bit Y plane followed by 2x2 subsampled interleaved UV. Storage alone
    /// does not specify colorimetry; [`crate::ColorConverter`] uses BT.709 limited range.
    Nv12,
}

impl PixelFormat {
    /// The corresponding DXGI storage format.
    pub fn dxgi(self) -> DXGI_FORMAT {
        match self {
            Self::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
            Self::R8 => DXGI_FORMAT_R8_UNORM,
            Self::Nv12 => DXGI_FORMAT_NV12,
        }
    }

    pub(crate) fn from_dxgi(format: DXGI_FORMAT) -> Result<Self, Error> {
        match format {
            DXGI_FORMAT_B8G8R8A8_UNORM => Ok(Self::Bgra8),
            DXGI_FORMAT_R8_UNORM => Ok(Self::R8),
            DXGI_FORMAT_NV12 => Ok(Self::Nv12),
            _ => Err(Error::message(
                ErrorKind::UnsupportedFormat,
                "validate texture format",
                format!("unsupported DXGI format {}", format.0),
            )),
        }
    }

    pub(crate) fn layout(self, size: [u32; 2]) -> Result<(usize, usize), Error> {
        if size
            .iter()
            .any(|&v| v == 0 || v > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)
        {
            return Err(Error::invalid(
                "image dimensions must be between 1 and the D3D11 2D texture limit",
            ));
        }
        if self == Self::Nv12 && size.iter().any(|v| v % 2 != 0) {
            return Err(Error::invalid("NV12 dimensions must be even"));
        }
        let row = size[0] as usize * if self == Self::Bgra8 { 4 } else { 1 };
        let rows = size[1] as usize * if self == Self::Nv12 { 3 } else { 2 } / 2;
        Ok((row, rows))
    }
}

/// An owned GPU texture, or a crop sharing that owned texture.
///
/// Cloning shares stable pixels; each upload, copy or conversion creates a new
/// texture. This type never borrows a capture pool surface or decoder sample.
/// Native texture access must not mutate these pixels while another consumer
/// uses them. GPU copies are queued; [`Self::readback`] is an explicit wait.
#[derive(Clone, Debug)]
pub struct Image {
    pub(crate) device: Arc<Device>,
    pub(crate) texture: ID3D11Texture2D,
    _lease: Option<Arc<PooledTexture>>,
    format: PixelFormat,
    pub(crate) size: [u32; 2],
    pub(crate) origin: [u32; 2],
}

impl Image {
    pub(crate) fn owned(
        device: Arc<Device>,
        texture: ID3D11Texture2D,
        format: PixelFormat,
        size: [u32; 2],
    ) -> Self {
        Self {
            device,
            texture,
            _lease: None,
            format,
            size,
            origin: [0, 0],
        }
    }

    pub(crate) fn owned_pooled(
        device: Arc<Device>,
        texture: ID3D11Texture2D,
        lease: Arc<PooledTexture>,
        format: PixelFormat,
        size: [u32; 2],
    ) -> Self {
        Self {
            device,
            texture,
            _lease: Some(lease),
            format,
            size,
            origin: [0, 0],
        }
    }

    /// The shared device owning this image.
    pub fn device(&self) -> &Arc<Device> {
        &self.device
    }
    /// Owned native texture. Respect [`Self::origin`] and [`Self::size`].
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
    /// Texture subresource containing this image. Owned images always use zero.
    pub fn subresource(&self) -> u32 {
        0
    }
    /// Logical width and height in pixels, excluding texture padding.
    pub fn size(&self) -> [u32; 2] {
        self.size
    }
    /// Top-left pixel of this image in the owned texture.
    pub fn origin(&self) -> [u32; 2] {
        self.origin
    }
    /// Native pixel storage format.
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// Make an independently owned copy of a native texture slice on this device.
    ///
    /// The source may be an array slice, but must have one mip and no MSAA.
    /// `size` selects visible top-left content. The full source slice is copied
    /// before its producer is allowed to recycle it, with no CPU pixel readback.
    /// Cross-device input is rejected; no implicit device transfer occurs.
    pub fn copy_from(
        device: Arc<Device>,
        texture: &ID3D11Texture2D,
        subresource: u32,
        size: [u32; 2],
    ) -> Result<Self, Error> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: texture is a live owned COM interface and desc is initialized output storage.
        unsafe { texture.GetDesc(&mut desc) };
        // SAFETY: the resource owns the returned device reference.
        if unsafe { texture.GetDevice() }.graphics("query source texture device")? != device.raw {
            return Err(Error::mismatch());
        }
        let format = PixelFormat::from_dxgi(desc.Format)?;
        format.layout(size)?;
        if desc.MipLevels != 1
            || subresource >= desc.ArraySize
            || desc.SampleDesc.Count != 1
            || size[0] > desc.Width
            || size[1] > desc.Height
        {
            return Err(Error::invalid(
                "source texture slice, sample count or visible bounds are invalid",
            ));
        }
        let (owned, lease) = device.acquire_texture(
            [desc.Width, desc.Height],
            format,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;
        device.with_context(|c| {
            // SAFETY: both same-device resources have identical formats/dimensions; the slice was validated.
            unsafe { c.CopySubresourceRegion(&owned, 0, 0, 0, 0, texture, subresource, None) };
        });
        device.check_status()?;
        Ok(Self::owned_pooled(device, owned, lease, format, size))
    }

    /// Share an in-bounds crop without copying pixels. NV12 crops must align
    /// their origin and dimensions to the 2x2 chroma grid.
    pub fn crop(&self, origin: [u32; 2], size: [u32; 2]) -> Result<Self, Error> {
        self.format.layout(size)?;
        if (0..2).any(|i| u64::from(origin[i]) + u64::from(size[i]) > u64::from(self.size[i])) {
            return Err(Error::invalid("crop lies outside the image"));
        }
        if self.format == PixelFormat::Nv12 && origin.iter().any(|v| v % 2 != 0) {
            return Err(Error::invalid("NV12 crop origin must be even"));
        }
        Ok(Self {
            origin: [self.origin[0] + origin[0], self.origin[1] + origin[1]],
            size,
            ..self.clone()
        })
    }

    fn region(&self) -> D3D11_BOX {
        D3D11_BOX {
            left: self.origin[0],
            top: self.origin[1],
            right: self.origin[0] + self.size[0],
            bottom: self.origin[1] + self.size[1],
            back: 1,
            ..Default::default()
        }
    }

    /// Copy this crop into a new tightly sized texture with origin `[0, 0]`.
    pub fn copy_owned(&self) -> Result<Self, Error> {
        let (texture, lease) = self.device.acquire_texture(
            self.size,
            self.format,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;
        self.device.with_context(|c| {
            // SAFETY: crop invariants guarantee aligned, in-bounds same-format copies.
            unsafe {
                c.CopySubresourceRegion(
                    &texture,
                    0,
                    0,
                    0,
                    0,
                    &self.texture,
                    0,
                    Some(&self.region()),
                )
            };
        });
        self.device.check_status()?;
        Ok(Self::owned_pooled(
            self.device.clone(),
            texture,
            lease,
            self.format,
            self.size,
        ))
    }

    /// Blocking readback of this crop, tightly packed and top-down. BGRA8 and
    /// R8 have no row padding. NV12 returns all Y rows followed by UV rows with
    /// pitch equal to width. This is an explicit CPU transfer, not a frame path.
    pub fn readback(&self) -> Result<Vec<u8>, Error> {
        let (row_bytes, rows) = self.format.layout(self.size)?;
        let mut desc = Device::descriptor(self.size, self.format, 0);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        // SAFETY: staging is unbound, single-subresource and has no initial data pointer.
        unsafe {
            self.device
                .raw
                .CreateTexture2D(&desc, None, Some(&mut staging))
        }
        .graphics("create readback texture")?;
        let staging = output(staging, "create readback texture")?;
        self.device.with_context(|c| {
            // SAFETY: same-format staging destination matches the validated crop dimensions.
            unsafe {
                c.CopySubresourceRegion(
                    &staging,
                    0,
                    0,
                    0,
                    0,
                    &self.texture,
                    0,
                    Some(&self.region()),
                )
            };
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: map is output storage for a live staging resource; Unmap is paired below.
            unsafe { c.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)) }
                .graphics("map readback texture")?;
            let result = if map.pData.is_null() || (map.RowPitch as usize) < row_bytes {
                Err(Error::message(
                    ErrorKind::Platform,
                    "map readback texture",
                    "invalid mapped pointer or stride",
                ))
            } else {
                let mut bytes = vec![0; row_bytes * rows];
                for y in 0..rows {
                    // SAFETY: D3D exposes rows at RowPitch, including both NV12 planes; each destination row is allocated and disjoint.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                            bytes.as_mut_ptr().add(y * row_bytes),
                            row_bytes,
                        )
                    };
                }
                Ok(bytes)
            };
            // SAFETY: one successful Map above, still under the same context lock.
            unsafe { c.Unmap(&staging, 0) };
            result
        })
    }
}
