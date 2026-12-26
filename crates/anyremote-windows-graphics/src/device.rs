use std::{
    collections::VecDeque,
    marker::PhantomData,
    rc::Rc,
    sync::{Arc, Mutex, Weak},
};

use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIAdapter},
        },
    },
    core::Interface,
};

use crate::{
    Error, Image, PixelFormat,
    error::{NativeResult, output},
};

/// Device creation policy. Software rendering is always an explicit choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevicePolicy {
    /// Require a hardware adapter; device creation failure is returned.
    #[default]
    Hardware,
    /// Use Windows Advanced Rasterization Platform explicitly.
    Warp,
    /// Try hardware first, permitting WARP only if device creation fails.
    HardwareOrWarp,
}

/// The implementation selected when the device was created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    /// A hardware adapter.
    Hardware,
    /// The Windows software rasterizer.
    Warp,
}

const MAX_POOLED_PER_KEY: usize = 4;
const MAX_POOLED_TOTAL: usize = 8;

type PoolKey = ([u32; 2], PixelFormat, u32);

struct PoolEntry {
    key: PoolKey,
    texture: ID3D11Texture2D,
}

#[derive(Default)]
pub(crate) struct TexturePool {
    free: Mutex<VecDeque<PoolEntry>>,
}

impl std::fmt::Debug for TexturePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.free.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("TexturePool")
            .field("idle_textures", &len)
            .finish()
    }
}

pub(crate) struct PooledTexture {
    texture: Option<ID3D11Texture2D>,
    key: PoolKey,
    pool: Weak<TexturePool>,
}

impl std::fmt::Debug for PooledTexture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledTexture")
            .field("key", &self.key)
            .finish()
    }
}

impl Drop for PooledTexture {
    fn drop(&mut self) {
        if let Some(texture) = self.texture.take()
            && let Some(pool) = self.pool.upgrade()
        {
            let mut free = pool.free.lock().unwrap_or_else(|e| e.into_inner());
            let same_key = free.iter().filter(|entry| entry.key == self.key).count();
            if same_key < MAX_POOLED_PER_KEY {
                free.push_back(PoolEntry {
                    key: self.key,
                    texture,
                });
                while free.len() > MAX_POOLED_TOTAL {
                    free.pop_front();
                }
            }
        }
    }
}

/// A shared D3D11 device and its serialized immediate context.
///
/// Images retain an `Arc` to their device. There is no worker, COM apartment,
/// polling loop or hidden device replacement. Device loss requires creating a
/// new device and rebuilding the resources that depend on it.
#[derive(Debug)]
pub struct Device {
    // Declared before `context` and `raw` so cached textures release before the device drops.
    pool: Arc<TexturePool>,
    pub(crate) raw: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    multithread: ID3D10Multithread,
    kind: DeviceKind,
}

pub(crate) struct Guard<'a>(&'a ID3D10Multithread, PhantomData<Rc<()>>);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        // SAFETY: the non-Send guard leaves the same native lock it entered.
        unsafe { self.0.Leave() };
    }
}

impl Device {
    /// Create a device with BGRA support and a protected immediate context.
    /// Hardware devices also request video support for Media Foundation use.
    /// A permitted fallback is observable through [`Self::kind`].
    pub fn new(policy: DevicePolicy) -> Result<Arc<Self>, Error> {
        match policy {
            DevicePolicy::Hardware => Self::create(DeviceKind::Hardware),
            DevicePolicy::Warp => Self::create(DeviceKind::Warp),
            DevicePolicy::HardwareOrWarp => {
                Self::create(DeviceKind::Hardware).or_else(|_| Self::create(DeviceKind::Warp))
            }
        }
    }

    fn create(kind: DeviceKind) -> Result<Arc<Self>, Error> {
        let (mut raw, mut context) = (None, None);
        let hardware = kind == DeviceKind::Hardware;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT
            | if hardware {
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT
            } else {
                D3D11_CREATE_DEVICE_FLAG(0)
            };
        // SAFETY: outputs are initialized local Options; no borrowed adapter or initial data.
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                if hardware {
                    D3D_DRIVER_TYPE_HARDWARE
                } else {
                    D3D_DRIVER_TYPE_WARP
                },
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut raw),
                None,
                Some(&mut context),
            )
        }
        .graphics("create D3D11 device")?;
        let raw = output(raw, "create D3D11 device")?;
        let context = output(context, "create immediate context")?;
        let multithread: ID3D10Multithread = raw.cast().graphics("query D3D multithread lock")?;
        // SAFETY: this is the newly created device's multithread interface.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        Ok(Arc::new(Self {
            pool: Arc::new(TexturePool::default()),
            raw,
            context,
            multithread,
            kind,
        }))
    }

    /// Whether hardware or explicitly permitted WARP was selected.
    pub fn kind(&self) -> DeviceKind {
        self.kind
    }

    /// Native device for codecs and other GPU consumers on this same device.
    /// Serialize immediate-context access with [`Self::with_context`].
    pub fn raw(&self) -> &ID3D11Device {
        &self.raw
    }

    /// Serialize a group of immediate-context operations with the native lock.
    ///
    /// The lock is released even if the callback panics. Do not retain or use a
    /// cloned context outside this callback, and do not perform blocking I/O
    /// while holding it. GPU operations may alter pipeline bindings; callers
    /// must establish their own state before drawing.
    pub fn with_context<T>(&self, f: impl FnOnce(&ID3D11DeviceContext) -> T) -> T {
        let _guard = self.lock();
        f(&self.context)
    }

    /// Submit all queued D3D11 immediate-context commands to the GPU scheduler.
    ///
    /// Required before handing a freshly rendered texture to a separate GPU
    /// hardware engine (e.g. NVENC via Media Foundation) or before releasing a
    /// DXVA decoder output surface after copying from it.
    pub fn flush(&self) {
        self.with_context(|c| {
            // SAFETY: immediate context is live and protected by `with_context`.
            unsafe { c.Flush() };
        });
    }

    pub(crate) fn lock(&self) -> Guard<'_> {
        // SAFETY: this interface remains live for the guard's borrowed lifetime.
        unsafe { self.multithread.Enter() };
        Guard(&self.multithread, PhantomData)
    }

    /// Upload top-down pixels into an independently owned GPU image.
    ///
    /// `row_pitch` is in bytes and may include padding. NV12 uses the same pitch
    /// for both planes: all Y rows followed by interleaved UV rows. Its width
    /// and height must be even. The input is copied before this method returns.
    pub fn upload(
        self: &Arc<Self>,
        format: PixelFormat,
        size: [u32; 2],
        bytes: &[u8],
        row_pitch: u32,
    ) -> Result<Image, Error> {
        let (row_bytes, rows) = format.layout(size)?;
        if (row_pitch as usize) < row_bytes {
            return Err(Error::invalid(
                "upload row pitch is shorter than a pixel row",
            ));
        }
        let required = (rows - 1)
            .checked_mul(row_pitch as usize)
            .and_then(|n| n.checked_add(row_bytes))
            .ok_or_else(|| Error::invalid("upload byte size overflow"))?;
        if bytes.len() < required {
            return Err(Error::invalid(
                "upload buffer is shorter than the declared layout",
            ));
        }
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: row_pitch,
            SysMemSlicePitch: 0,
        };
        let desc = Self::descriptor(size, format, D3D11_BIND_SHADER_RESOURCE.0 as u32);
        let mut texture = None;
        // SAFETY: layout and complete buffer length were validated; CreateTexture2D copies it synchronously.
        unsafe {
            self.raw
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))
        }
        .graphics("upload image")?;
        Ok(Image::owned(
            self.clone(),
            output(texture, "upload image")?,
            format,
            size,
        ))
    }

    pub(crate) fn descriptor(
        size: [u32; 2],
        format: PixelFormat,
        bind: u32,
    ) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Width: size[0],
            Height: size[1],
            MipLevels: 1,
            ArraySize: 1,
            Format: format.dxgi(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            ..Default::default()
        }
    }

    pub(crate) fn acquire_texture(
        &self,
        size: [u32; 2],
        format: PixelFormat,
        bind: u32,
    ) -> Result<(ID3D11Texture2D, Arc<PooledTexture>), Error> {
        format.layout(size)?;
        let key = (size, format, bind);
        let reused = {
            let mut free = self.pool.free.lock().unwrap_or_else(|e| e.into_inner());
            free.iter()
                .position(|entry| entry.key == key)
                .and_then(|idx| free.remove(idx))
                .map(|entry| entry.texture)
        };
        let texture = match reused {
            Some(tex) => tex,
            None => self.texture(size, format, bind)?,
        };
        let lease = Arc::new(PooledTexture {
            texture: Some(texture.clone()),
            key,
            pool: Arc::downgrade(&self.pool),
        });
        Ok((texture, lease))
    }

    pub(crate) fn texture(
        &self,
        size: [u32; 2],
        format: PixelFormat,
        bind: u32,
    ) -> Result<ID3D11Texture2D, Error> {
        format.layout(size)?;
        let mut texture = None;
        // SAFETY: the complete descriptor has one mip, one slice, no MSAA or initial pointer.
        unsafe {
            self.raw.CreateTexture2D(
                &Self::descriptor(size, format, bind),
                None,
                Some(&mut texture),
            )
        }
        .graphics("create image texture")?;
        output(texture, "create image texture")
    }

    /// Check the device's reported removal state without waiting for GPU work.
    pub fn check_status(&self) -> Result<(), Error> {
        // SAFETY: this query only accesses the owned device's status.
        unsafe { self.raw.GetDeviceRemovedReason() }.graphics("check D3D device status")
    }
}
