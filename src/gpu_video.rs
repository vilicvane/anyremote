//! D3D11 image ownership, color conversion and explicit diagnostic readback.
//! All immediate-context transactions share the device's multithread lock.
use crate::video_alpha::{Alpha, MAX_TILES, TILE, TILE_BYTES};
use anyhow::{Context, Result, ensure};
use std::{mem::ManuallyDrop, sync::Arc};
use windows::{
    Win32::{
        Foundation::{HMODULE, RECT},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                D3D_SRV_DIMENSION_TEXTURE2D, Fxc::D3DCompile, ID3DBlob,
            },
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIAdapter},
        },
    },
    core::{Interface, PCSTR, s},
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
        unsafe {
            self.0.Leave();
        }
    }
}
impl Device {
    pub fn new() -> Result<Arc<Self>> {
        let mut raw = None;
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut raw),
                None,
                None,
            )?;
        }
        Self::from_raw(raw.context("Missing D3D11 video device")?)
    }
    pub fn from_raw(raw: ID3D11Device) -> Result<Arc<Self>> {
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
        ensure!(
            size[0] > 0 && size[1] > 0 && size.iter().all(|&v| v <= 8192),
            "Invalid GPU image size"
        );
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
        unsafe {
            self.raw.CreateTexture2D(&desc, None, Some(&mut texture))?;
        }
        texture.context("Missing GPU texture")
    }
    pub fn upload(
        self: &Arc<Self>,
        bytes: &[u8],
        size: [u32; 2],
        format: DXGI_FORMAT,
        stride: u32,
    ) -> Result<Image> {
        let bytes_per_pixel = match format {
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R32_UINT => 4,
            DXGI_FORMAT_R8_UNORM => 1,
            _ => anyhow::bail!("Unsupported upload format"),
        };
        ensure!(
            size[0] > 0
                && size[1] > 0
                && size.iter().all(|&n| n <= 8192)
                && stride >= size[0] * bytes_per_pixel,
            "Invalid upload stride or dimensions"
        );
        ensure!(
            stride > 0 && bytes.len() == stride as usize * size[1] as usize,
            "Invalid upload length"
        );
        let texture = self.texture(size, format, D3D11_BIND_SHADER_RESOURCE.0 as u32)?;
        let _guard = self.lock();
        unsafe {
            self.context
                .UpdateSubresource(&texture, 0, None, bytes.as_ptr().cast(), stride, 0);
        }
        Ok(Image {
            device: self.clone(),
            texture,
            subresource: 0,
            size,
            origin: [0, 0],
        })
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
    pub fn crop(&self, origin: [u32; 2], size: [u32; 2]) -> Result<Self> {
        self.validate()?;
        ensure!(
            size[0] > 0
                && size[1] > 0
                && (0..2)
                    .all(|i| u64::from(origin[i]) + u64::from(size[i]) <= u64::from(self.size[i])),
            "GPU crop outside image"
        );
        Ok(Self {
            origin: [self.origin[0] + origin[0], self.origin[1] + origin[1]],
            size,
            ..self.clone()
        })
    }
    pub fn copy_from(
        device: Arc<Device>,
        texture: &ID3D11Texture2D,
        subresource: u32,
        size: [u32; 2],
    ) -> Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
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

fn shader(source: &str, entry: PCSTR, profile: PCSTR) -> Result<Vec<u8>> {
    unsafe {
        let mut blob = None;
        let mut errors: Option<ID3DBlob> = None;
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            entry,
            profile,
            1 << 15,
            0,
            &mut blob,
            Some(&mut errors),
        )
        .map_err(|e| {
            let detail = errors
                .as_ref()
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer().cast(),
                        b.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            anyhow::anyhow!("GPU shader: {e}: {detail}")
        })?;
        let blob = blob.context("Missing shader bytecode")?;
        Ok(
            std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())
                .to_vec(),
        )
    }
}

pub struct Renderer {
    device: Arc<Device>,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    rasterizer: ID3D11RasterizerState,
}
impl Renderer {
    /// A fullscreen triangle uses integer pixel loads, preserving exact alpha.
    pub fn new(device: Arc<Device>, pixel_source: &str) -> Result<Self> {
        const VERTEX: &str = "float4 main(uint id:SV_VertexID):SV_Position { return float4(id==2?3:-1,id==1?-3:1,0,1); }";
        let vs = shader(VERTEX, s!("main"), s!("vs_5_0"))?;
        let ps = shader(pixel_source, s!("main"), s!("ps_5_0"))?;
        unsafe {
            let (mut vertex, mut pixel, mut constants) = (None, None, None);
            device
                .raw
                .CreateVertexShader(&vs, None, Some(&mut vertex))?;
            device.raw.CreatePixelShader(&ps, None, Some(&mut pixel))?;
            let mut rasterizer = None;
            device.raw.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut rasterizer),
            )?;
            device.raw.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
            Ok(Self {
                device,
                vertex: vertex.context("Missing vertex shader")?,
                pixel: pixel.context("Missing pixel shader")?,
                constants: constants.context("Missing shader constants")?,
                rasterizer: rasterizer.context("Missing rasterizer")?,
            })
        }
    }
    pub fn draw(
        &self,
        inputs: &[Image],
        outputs: &[ID3D11Texture2D],
        size: [u32; 2],
        constants: [u32; 8],
    ) -> Result<()> {
        let _guard = self.device.lock();
        unsafe {
            let mut sources = Vec::new();
            for image in inputs {
                image.validate()?;
                ensure!(
                    image.device.raw == self.device.raw && image.subresource == 0,
                    "Shader input device/subresource mismatch"
                );
                if image.validate()?.Format == DXGI_FORMAT_NV12 {
                    for format in [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM] {
                        let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                            Format: format,
                            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_SRV {
                                    MostDetailedMip: 0,
                                    MipLevels: 1,
                                },
                            },
                        };
                        let mut view = None;
                        self.device.raw.CreateShaderResourceView(
                            &image.texture,
                            Some(&desc),
                            Some(&mut view),
                        )?;
                        sources.push(view);
                    }
                } else {
                    let mut view = None;
                    self.device.raw.CreateShaderResourceView(
                        &image.texture,
                        None,
                        Some(&mut view),
                    )?;
                    sources.push(view);
                }
            }
            let mut targets = Vec::new();
            for texture in outputs {
                let mut view = None;
                self.device
                    .raw
                    .CreateRenderTargetView(texture, None, Some(&mut view))?;
                targets.push(view);
            }
            let c = &self.device.context;
            c.ClearState();
            c.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
            c.VSSetShader(&self.vertex, None);
            c.PSSetShader(&self.pixel, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetShaderResources(0, Some(&sources));
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.RSSetState(&self.rasterizer);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: size[0] as f32,
                Height: size[1] as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.OMSetRenderTargets(Some(&targets), None);
            c.Draw(3, 0);
            c.ClearState();
        }
        Ok(())
    }
}

pub struct ColorConverter {
    device: Arc<Device>,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    size: [u32; 2],
    frame: std::cell::Cell<u32>,
}
impl ColorConverter {
    pub fn new(device: Arc<Device>, size: [u32; 2]) -> Result<Self> {
        ensure!(
            size == crate::video_codec::coded_size(size[0], size[1])?,
            "Invalid video processor dimensions"
        );
        unsafe {
            let video: ID3D11VideoDevice = device.raw.cast()?;
            let enumerator =
                video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputWidth: size[0],
                    InputHeight: size[1],
                    OutputWidth: size[0],
                    OutputHeight: size[1],
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                })?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            Ok(Self {
                device,
                enumerator,
                processor,
                size,
                frame: std::cell::Cell::new(0),
            })
        }
    }
    pub fn convert(&self, input: &ID3D11Texture2D, subresource: u32, nv12: bool) -> Result<Image> {
        let _guard = self.device.lock();
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            input.GetDesc(&mut desc);
            ensure!(
                input.GetDevice()? == self.device.raw
                    && desc.MipLevels == 1
                    && subresource < desc.ArraySize
                    && desc.Width >= self.size[0]
                    && desc.Height >= self.size[1]
                    && desc.SampleDesc.Count == 1,
                "Invalid video processor input"
            );
            ensure!(
                desc.Format
                    == if nv12 {
                        DXGI_FORMAT_B8G8R8A8_UNORM
                    } else {
                        DXGI_FORMAT_NV12
                    },
                "Invalid video processor format"
            );
            let format = if nv12 {
                DXGI_FORMAT_NV12
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let texture = self.device.texture(
                self.size,
                format,
                (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            )?;
            let video: ID3D11VideoDevice = self.device.raw.cast()?;
            let context: ID3D11VideoContext1 = self.device.context.cast()?;
            let (mut source, mut target) = (None, None);
            video.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: subresource,
                        },
                    },
                    ..Default::default()
                },
                Some(&mut source),
            )?;
            video.CreateVideoProcessorOutputView(
                &texture,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                },
                Some(&mut target),
            )?;
            let full = RECT {
                left: 0,
                top: 0,
                right: self.size[0] as i32,
                bottom: self.size[1] as i32,
            };
            context.VideoProcessorSetStreamAutoProcessingMode(&self.processor, 0, false);
            context.VideoProcessorSetStreamFrameFormat(
                &self.processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&full));
            context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&full));
            context.VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&full));
            let rgb = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            let yuv = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
            context.VideoProcessorSetStreamColorSpace1(
                &self.processor,
                0,
                if nv12 { rgb } else { yuv },
            );
            context
                .VideoProcessorSetOutputColorSpace1(&self.processor, if nv12 { yuv } else { rgb });
            // Frame identity is part of the processor contract. Reusing zero
            // permits a driver to reuse temporal processing of an earlier frame.
            let frame = self.frame.get();
            self.frame.set(frame.wrapping_add(1));
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                InputFrameOrField: frame,
                pInputSurface: ManuallyDrop::new(source),
                ..Default::default()
            };
            let result = context.VideoProcessorBlt(
                &self.processor,
                target.as_ref().context("Missing processor output")?,
                frame,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            Ok(Image {
                device: self.device.clone(),
                texture,
                subresource: 0,
                size: self.size,
                origin: [0, 0],
            })
        }
    }
}

const PREPARE: &str = r#"
Texture2D<float4> image:register(t0);
cbuffer Params:register(b0) { uint4 region; uint4 unused; };
struct Out { float4 color:SV_Target0; float alpha:SV_Target1; };
Out main(float4 pos:SV_Position) {
 uint2 p=region.xy+min(uint2(pos.xy),region.zw-1);
 float4 v=image.Load(int3(p,0));
 Out o; o.color=float4(v.a>0?saturate(v.rgb/v.a):0,1); o.alpha=v.a; return o;
}
"#;
pub struct EncoderInput {
    device: Arc<Device>,
    renderer: Renderer,
    alpha_reduce: Renderer,
    alpha_pack: Renderer,
    converter: ColorConverter,
    size: [u32; 2],
}

/// CPU fallback and GPU frames share explicit ownership, never implicit readback.
#[derive(Clone)]
pub enum Pixels {
    Cpu(Vec<u8>),
    Gpu(Image),
}
impl Default for Pixels {
    fn default() -> Self {
        Self::Cpu(Vec::new())
    }
}
impl From<Vec<u8>> for Pixels {
    fn from(v: Vec<u8>) -> Self {
        Self::Cpu(v)
    }
}
impl Pixels {
    pub fn len(&self) -> usize {
        match self {
            Self::Cpu(v) => v.len(),
            Self::Gpu(v) => v.size[0] as usize * v.size[1] as usize * 4,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn read(&self) -> Result<std::borrow::Cow<'_, [u8]>> {
        Ok(match self {
            Self::Cpu(v) => std::borrow::Cow::Borrowed(v),
            Self::Gpu(v) => std::borrow::Cow::Owned(v.read()?),
        })
    }
    pub fn region(&self, size: [u32; 2], origin: [u32; 2], region: [u32; 2]) -> Result<Vec<u8>> {
        ensure!(
            self.len() == size[0] as usize * size[1] as usize * 4
                && (0..2)
                    .all(|i| u64::from(origin[i]) + u64::from(region[i]) <= u64::from(size[i])),
            "Invalid pixel region"
        );
        match self {
            Self::Gpu(v) => v.crop(origin, region)?.read(),
            Self::Cpu(v) => {
                let mut out = Vec::with_capacity(region[0] as usize * region[1] as usize * 4);
                for y in origin[1]..origin[1] + region[1] {
                    let start = (y as usize * size[0] as usize + origin[0] as usize) * 4;
                    out.extend_from_slice(&v[start..start + region[0] as usize * 4]);
                }
                Ok(out)
            }
        }
    }
}

const RESTORE: &str = r#"
Texture2D<float> luma:register(t0);Texture2D<float2> chroma:register(t1);Texture2D<float> alpha:register(t2);
cbuffer Params:register(b0) { uint4 region; uint4 options; };
float4 main(float4 pos:SV_Position):SV_Target {
 uint2 p=uint2(pos.xy);float y=(luma.Load(int3(p,0))*255-16)/219;
 float2 uv=(chroma.Load(int3(p/2,0))*255-128)/224;
 float3 rgb=saturate(float3(y+1.5748*uv.y,y-.187324*uv.x-.468124*uv.y,y+1.8556*uv.x));
 float a=options.x==0?1:alpha.Load(int3(p,0));return float4(rgb*a,a);
}
"#;
pub struct DecoderOutput {
    device: Arc<Device>,
    size: [u32; 2],
    renderer: Renderer,
}
impl DecoderOutput {
    pub fn new(device: Arc<Device>, size: [u32; 2]) -> Result<Self> {
        Ok(Self {
            size,
            renderer: Renderer::new(device.clone(), RESTORE)?,
            device,
        })
    }
    pub fn restore(
        &self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        size: [u32; 2],
        alpha: &Alpha,
    ) -> Result<Image> {
        let color = Image::copy_from(self.device.clone(), texture, subresource, self.size)?;
        ensure!(
            color.validate()?.Format == DXGI_FORMAT_NV12,
            "Invalid decoder GPU format"
        );
        alpha.validate(size)?;
        let opaque = matches!(alpha, Alpha::Opaque);
        let alpha = match alpha {
            Alpha::Full(bytes) => {
                Some(
                    self.device
                        .upload(bytes, size, DXGI_FORMAT_R8_UNORM, size[0])?,
                )
            }
            Alpha::Tiles { indices, pixels } => {
                let texture = self.device.texture(
                    size,
                    DXGI_FORMAT_R8_UNORM,
                    (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                )?;
                let _guard = self.device.lock();
                unsafe {
                    let mut target = None;
                    self.device
                        .raw
                        .CreateRenderTargetView(&texture, None, Some(&mut target))?;
                    self.device.context.ClearRenderTargetView(
                        target.as_ref().context("Missing alpha target")?,
                        &[1.0; 4],
                    );
                    for (&index, tile) in indices.iter().zip(pixels.as_chunks::<TILE_BYTES>().0) {
                        let x = index % size[0].div_ceil(TILE) * TILE;
                        let y = index / size[0].div_ceil(TILE) * TILE;
                        let region = D3D11_BOX {
                            left: x,
                            top: y,
                            right: (x + TILE).min(size[0]),
                            bottom: (y + TILE).min(size[1]),
                            back: 1,
                            ..Default::default()
                        };
                        self.device.context.UpdateSubresource(
                            &texture,
                            0,
                            Some(&region),
                            tile.as_ptr().cast(),
                            TILE,
                            0,
                        );
                    }
                }
                Some(Image {
                    device: self.device.clone(),
                    texture,
                    subresource: 0,
                    size,
                    origin: [0, 0],
                })
            }
            Alpha::Opaque => None,
        };
        let output = self.device.texture(
            size,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        )?;
        let mut sources = vec![color];
        if let Some(alpha) = alpha {
            sources.push(alpha);
        }
        self.renderer.draw(
            &sources,
            std::slice::from_ref(&output),
            size,
            [0, 0, size[0], size[1], u32::from(!opaque), 0, 0, 0],
        )?;
        Ok(Image {
            device: self.device.clone(),
            texture: output,
            subresource: 0,
            size,
            origin: [0, 0],
        })
    }
}
impl EncoderInput {
    pub fn new(device: Arc<Device>, size: [u32; 2]) -> Result<Self> {
        Ok(Self {
            renderer: Renderer::new(device.clone(), PREPARE)?,
            alpha_reduce: Renderer::new(device.clone(), ALPHA_REDUCE)?,
            alpha_pack: Renderer::new(device.clone(), ALPHA_PACK)?,
            converter: ColorConverter::new(device.clone(), size)?,
            device,
            size,
        })
    }
    pub fn prepare(&self, image: &Image) -> Result<(Image, Alpha)> {
        ensure!(
            image.validate()?.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                && crate::video_codec::coded_size(image.size[0], image.size[1])? == self.size,
            "Invalid encoder image"
        );
        let bind = (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32;
        let straight = self
            .device
            .texture(self.size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
        let alpha = self.device.texture(self.size, DXGI_FORMAT_R8_UNORM, bind)?;
        self.renderer.draw(
            std::slice::from_ref(image),
            &[straight.clone(), alpha.clone()],
            self.size,
            [
                image.origin[0],
                image.origin[1],
                image.size[0],
                image.size[1],
                0,
                0,
                0,
                0,
            ],
        )?;
        let nv12 = self.converter.convert(&straight, 0, true)?;
        let alpha = Image {
            device: self.device.clone(),
            texture: alpha,
            subresource: 0,
            size: image.size,
            origin: [0, 0],
        };
        Ok((nv12, self.read_alpha(&alpha)?))
    }
    fn read_alpha(&self, alpha: &Image) -> Result<Alpha> {
        let grid = alpha.size.map(|n| n.div_ceil(TILE));
        let bind = (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32;
        let mask = self.device.texture(grid, DXGI_FORMAT_R8_UNORM, bind)?;
        self.alpha_reduce.draw(
            std::slice::from_ref(alpha),
            std::slice::from_ref(&mask),
            grid,
            [alpha.size[0], alpha.size[1], 0, 0, 0, 0, 0, 0],
        )?;
        let mask = Image {
            device: self.device.clone(),
            texture: mask,
            subresource: 0,
            size: grid,
            origin: [0, 0],
        }
        .read()?;
        let indices: Vec<u32> = mask
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| (v != 255).then_some(i as u32))
            .collect();
        if indices.is_empty() {
            return Ok(Alpha::Opaque);
        }
        if indices.len() > MAX_TILES
            || indices.len() * TILE_BYTES >= alpha.size[0] as usize * alpha.size[1] as usize / 2
        {
            return Ok(Alpha::Full(alpha.read()?));
        }
        let rows = (indices.len() as u32).div_ceil(16);
        let mut ids = Vec::with_capacity(rows as usize * 16 * 4);
        for i in 0..rows as usize * 16 {
            ids.extend(indices.get(i).copied().unwrap_or(u32::MAX).to_le_bytes());
        }
        let ids = self
            .device
            .upload(&ids, [16, rows], DXGI_FORMAT_R32_UINT, 64)?;
        let size = [16 * TILE, rows * TILE];
        let atlas = self.device.texture(size, DXGI_FORMAT_R8_UNORM, bind)?;
        self.alpha_pack.draw(
            &[alpha.clone(), ids],
            std::slice::from_ref(&atlas),
            size,
            [alpha.size[0], alpha.size[1], grid[0], 0, 0, 0, 0, 0],
        )?;
        let atlas = Image {
            device: self.device.clone(),
            texture: atlas,
            subresource: 0,
            size,
            origin: [0, 0],
        }
        .read()?;
        let mut pixels = Vec::with_capacity(indices.len() * TILE_BYTES);
        for i in 0..indices.len() {
            for y in 0..TILE as usize {
                let start =
                    (i / 16 * TILE as usize + y) * size[0] as usize + i % 16 * TILE as usize;
                pixels.extend_from_slice(&atlas[start..start + TILE as usize]);
            }
        }
        Ok(Alpha::Tiles { indices, pixels })
    }
}

const ALPHA_REDUCE: &str = r#"
Texture2D<float> alpha:register(t0);cbuffer Params:register(b0){uint4 size;uint4 unused;};
float main(float4 pos:SV_Position):SV_Target {
 uint2 origin=uint2(pos.xy)*32;float value=1;
 for(uint y=0;y<32;y++) for(uint x=0;x<32;x++) {
  uint2 p=origin+uint2(x,y); if(all(p<size.xy))value=min(value,alpha.Load(int3(p,0)));
 }
 return value;
}
"#;
const ALPHA_PACK: &str = r#"
Texture2D<float> alpha:register(t0);Texture2D<uint> indices:register(t1);
cbuffer Params:register(b0){uint4 size;uint4 unused;};
float main(float4 pos:SV_Position):SV_Target {
 uint2 p=uint2(pos.xy);uint index=indices.Load(int3(p/32,0));if(index==0xffffffff)return 1;
 uint2 source=uint2(index%size.z,index/size.z)*32+p%32;
 return all(source<size.xy)?alpha.Load(int3(source,0)):1;
}
"#;
