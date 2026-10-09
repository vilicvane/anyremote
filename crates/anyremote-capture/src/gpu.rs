//! D3D11 image ownership and explicit diagnostic readback.
//! All immediate-context transactions share the device's multithread lock.
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use windows::{
    Win32::Graphics::{Direct3D10::ID3D10Multithread, Direct3D11::*, Dxgi::Common::*},
    core::Interface,
};

pub struct Device {
    pub raw: ID3D11Device,
    pub context: ID3D11DeviceContext,
    multithread: ID3D10Multithread,
}
// Enter/Leave must run on the same thread, like a native critical section.
pub struct Guard<'a>(&'a ID3D10Multithread, std::marker::PhantomData<*mut ()>);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        // SAFETY: this !Send guard is dropped on the same thread that entered the lock.
        unsafe {
            self.0.Leave();
        }
    }
}
impl Device {
    pub fn from_raw(raw: ID3D11Device) -> Result<Arc<Self>> {
        // SAFETY: raw is owned; the queried immediate context and lock interface retain COM references.
        unsafe {
            let context = raw.GetImmediateContext()?;
            let multithread: ID3D10Multithread = raw.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            Ok(Arc::new(Self {
                raw,
                context,
                multithread,
            }))
        }
    }
    pub fn lock(&self) -> Guard<'_> {
        // SAFETY: Guard pairs Leave on this same thread while borrowing the live lock interface.
        unsafe {
            self.multithread.Enter();
        }
        Guard(&self.multithread, std::marker::PhantomData)
    }
    pub fn texture(
        &self,
        size: [u32; 2],
        format: DXGI_FORMAT,
        bind: u32,
    ) -> Result<ID3D11Texture2D> {
        ensure!(size[0] > 0 && size[1] > 0, "Invalid GPU image size");
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size[0],
            Height: size[1],
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: desc is initialized and bounded; no initial pixels are borrowed.
        unsafe {
            self.raw.CreateTexture2D(&desc, None, Some(&mut texture))?;
        }
        texture.context("Missing GPU texture")
    }
}

/// An owned surface. No capture-pool buffer or decoder sample is borrowed.
#[derive(Clone)]
pub struct Image {
    pub device: Arc<Device>,
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
    pub size: [u32; 2],
    pub origin: [u32; 2],
}
impl Image {
    pub fn validate(&self) -> Result<D3D11_TEXTURE2D_DESC> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: self owns texture/device and desc is initialized writable output storage.
        unsafe {
            self.texture.GetDesc(&mut desc);
            ensure!(
                self.texture.GetDevice()? == self.device.raw,
                "Image belongs to another device"
            );
        }
        ensure!(
            desc.MipLevels == 1 && self.subresource < desc.ArraySize && desc.SampleDesc.Count == 1,
            "Invalid GPU subresource"
        );
        ensure!(
            self.size[0] > 0
                && self.size[1] > 0
                && u64::from(self.origin[0]) + u64::from(self.size[0]) <= u64::from(desc.Width)
                && u64::from(self.origin[1]) + u64::from(self.size[1]) <= u64::from(desc.Height),
            "Invalid GPU image bounds"
        );
        Ok(desc)
    }
    pub fn copy_from(
        device: Arc<Device>,
        texture: &ID3D11Texture2D,
        subresource: u32,
        size: [u32; 2],
    ) -> Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the borrowed live texture fills initialized descriptor storage.
        unsafe {
            texture.GetDesc(&mut desc);
        }
        ensure!(
            size[0] > 0
                && size[1] > 0
                && size[0] <= desc.Width
                && size[1] <= desc.Height
                && desc.MipLevels == 1
                && subresource < desc.ArraySize
                && desc.SampleDesc.Count == 1
                // SAFETY: the live texture returns an owned reference, compared against the destination device.
                && unsafe { texture.GetDevice()? } == device.raw,
            "GPU copy outside texture"
        );
        let owned = device.texture(
            [desc.Width, desc.Height],
            desc.Format,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;
        {
            let _guard = device.lock();
            let region = D3D11_BOX {
                right: desc.Width,
                bottom: desc.Height,
                back: 1,
                ..Default::default()
            };
            // SAFETY: matching device, subresource and bounds were checked; source and destination remain owned while commands are queued.
            unsafe {
                if desc.ArraySize == 1 {
                    device.context.CopyResource(&owned, texture);
                } else {
                    device.context.CopySubresourceRegion(
                        &owned,
                        0,
                        0,
                        0,
                        0,
                        texture,
                        subresource,
                        Some(&region),
                    );
                }
            }
        }
        Ok(Self {
            device,
            texture: owned,
            subresource: 0,
            size,
            origin: [0, 0],
        })
    }
    /// Explicit readback, used for lossless fallback, alpha and test oracles.
    pub fn read(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let _guard = self.device.lock();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: self retains the texture while retrieving initialized descriptor data.
        unsafe {
            self.texture.GetDesc(&mut desc);
        }
        let channels = match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM => 4,
            DXGI_FORMAT_R8_UNORM => 1,
            _ => anyhow::bail!("Unsupported GPU readback format"),
        };
        desc.Width = self.size[0];
        desc.Height = self.size[1];
        desc.ArraySize = 1;
        desc.MipLevels = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        // SAFETY: descriptor is a single-sample staging copy of a validated texture; output retains ownership.
        unsafe {
            self.device
                .raw
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
        }
        let staging = staging.context("Missing readback surface")?;
        let region = D3D11_BOX {
            left: self.origin[0],
            top: self.origin[1],
            right: self.origin[0] + self.size[0],
            bottom: self.origin[1] + self.size[1],
            back: 1,
            ..Default::default()
        };
        let c = &self.device.context;
        // SAFETY: validated bounds, live textures and the context lock cover copy/map/readback; row pitch and null are checked before copying and Unmap follows.
        unsafe {
            c.CopySubresourceRegion(
                &staging,
                0,
                0,
                0,
                0,
                &self.texture,
                self.subresource,
                Some(&region),
            );
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let result = (|| {
                let row = self.size[0] as usize * channels;
                ensure!(
                    !map.pData.is_null() && map.RowPitch as usize >= row,
                    "Invalid GPU readback stride"
                );
                let mut bytes = vec![0; row * self.size[1] as usize];
                for y in 0..self.size[1] as usize {
                    std::ptr::copy_nonoverlapping(
                        map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                        bytes.as_mut_ptr().add(y * row),
                        row,
                    );
                }
                Ok(bytes)
            })();
            c.Unmap(&staging, 0);
            result
        }
    }
}
