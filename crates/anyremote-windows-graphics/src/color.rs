use crate::{
    Device, Error, ErrorKind, Image, PixelFormat,
    error::{NativeResult, output},
};
use std::sync::Arc;
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D, Fxc::D3DCompile,
            ID3DBlob,
        },
        Direct3D11::*,
        Dxgi::Common::*,
    },
    core::s,
};

const VERTEX: &str =
    "float4 main(uint id:SV_VertexID):SV_Position { return float4(id==2?3:-1,id==1?-3:1,0,1); }";
const LUMA: &str = r#"
Texture2D<float4> image:register(t0);
cbuffer Params:register(b0) { uint4 region; uint4 options; };
float main(float4 pos:SV_Position):SV_Target {
 uint2 p=region.xy+min(uint2(pos.xy),region.zw-1);
 float3 rgb=image.Load(int3(p,0)).rgb;
 return (16+219*dot(rgb,float3(.2126,.7152,.0722)))/255;
}
"#;
const CHROMA: &str = r#"
Texture2D<float4> image:register(t0);
cbuffer Params:register(b0) { uint4 region; uint4 options; };
float2 main(float4 pos:SV_Position):SV_Target {
 uint2 p=uint2(pos.xy)*2;
 float3 rgb=0;
 [unroll] for(uint y=0;y<2;y++) [unroll] for(uint x=0;x<2;x++)
   rgb+=image.Load(int3(region.xy+min(p+uint2(x,y),region.zw-1),0)).rgb;
 rgb*=.25;
 float luma=dot(rgb,float3(.2126,.7152,.0722));
 return (128+224*float2((rgb.b-luma)/1.8556,(rgb.r-luma)/1.5748))/255;
}
"#;
// Integer chroma loads are deliberate. Filtering neighboring 2x2 blocks changes
// text edges; this keeps the research decoder's explicit sample selection.
const RESTORE_COLOR: &str = r#"
Texture2D<float> luma:register(t0);Texture2D<float2> chroma:register(t1);
cbuffer Params:register(b0) { uint4 region; uint4 options; };
float4 main(float4 pos:SV_Position):SV_Target {
 uint2 p=region.xy+(uint2(pos.xy)-options.xy);
 float y=(luma.Load(int3(p,0))*255-16)/219;
 float2 uv=(chroma.Load(int3(p/2,0))*255-128)/224;
 float3 rgb=saturate(float3(y+1.5748*uv.y,y-.187324*uv.x-.468124*uv.y,y+1.8556*uv.x));
 return float4(rgb,1);
}
"#;
const ALPHA: &str = r#"
Texture2D<float4> image:register(t0);Texture2D<float> alpha:register(t1);
cbuffer Params:register(b0) { uint4 region; uint4 options; };
float4 main(float4 pos:SV_Position):SV_Target {
 uint2 p=uint2(pos.xy);float4 v=image.Load(int3(region.xy+p,0));
 if(options.x==0) return float4(v.rgb*v.a,v.a);
 if(options.x==1) return float4(v.a>0?saturate(v.rgb/v.a):0,v.a);
 if(options.x==2) return float4(v.a,0,0,1);
 float a=alpha.Load(int3(options.yz+p,0));return float4(v.rgb*a,a);
}
"#;
const OPAQUE: &str = r#"
Texture2D<float4> image:register(t0);
cbuffer Params:register(b0) { uint4 region; uint4 options; };
float main(float4 pos:SV_Position):SV_Target {
 uint2 p=uint2(pos.xy)*16;float minimum=1;
 [loop] for(uint y=0;y<16;y++) [loop] for(uint x=0;x<16;x++) {
  uint2 q=p+uint2(x,y);
  if(all(q<region.zw)) {float4 v=image.Load(int3(region.xy+q,0));minimum=min(minimum,options.x==0?v.a:v.r);}
 }
 return minimum;
}
"#;

/// Fixed GPU color and alpha operations on a single shared device.
///
/// Color conversion uses BT.709 coefficients and limited-range 8-bit NV12.
/// Encoding averages each 2x2 RGB block for its UV sample; decoding uses the
/// exact containing sample (`pixel / 2`), with no implicit chroma interpolation.
/// BGRA values are nonlinear R'G'B'; no transfer-function or HDR conversion is
/// performed. Every result owns a new texture. Pipeline bindings are cleared.
pub struct ColorConverter {
    device: Arc<Device>,
    luma: Renderer,
    chroma: Renderer,
    color: Renderer,
    alpha: Renderer,
    opaque: Renderer,
}

impl ColorConverter {
    /// Compile the fixed shaders on a shared device. No CPU conversion fallback
    /// is implicit; unsupported native formats or views return a native error.
    pub fn new(device: Arc<Device>) -> Result<Self, Error> {
        Ok(Self {
            luma: Renderer::new(device.clone(), LUMA)?,
            chroma: Renderer::new(device.clone(), CHROMA)?,
            color: Renderer::new(device.clone(), RESTORE_COLOR)?,
            alpha: Renderer::new(device.clone(), ALPHA)?,
            opaque: Renderer::new(device.clone(), OPAQUE)?,
            device,
        })
    }

    fn check(&self, image: &Image, format: PixelFormat) -> Result<(), Error> {
        if image.device.raw != self.device.raw {
            return Err(Error::mismatch());
        }
        if image.format() != format {
            return Err(Error::message(
                ErrorKind::UnsupportedFormat,
                "convert image",
                format!("expected {format:?}, received {:?}", image.format()),
            ));
        }
        Ok(())
    }

    fn target(&self, size: [u32; 2], format: PixelFormat) -> Result<Image, Error> {
        let (texture, lease) = self.device.acquire_texture(
            size,
            format,
            (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        )?;
        Ok(Image::owned_pooled(
            self.device.clone(),
            texture,
            lease,
            format,
            size,
        ))
    }

    /// Convert straight (unpremultiplied) BGRA8 to BT.709 limited-range NV12.
    ///
    /// Alpha is ignored. `coded_size` must be even and at least the visible
    /// size. Padding repeats the last visible row/column entirely on the GPU.
    /// Use [`Self::unpremultiply`] first for premultiplied capture pixels.
    pub fn to_nv12(&self, input: &Image, coded_size: [u32; 2]) -> Result<Image, Error> {
        self.check(input, PixelFormat::Bgra8)?;
        PixelFormat::Nv12.layout(coded_size)?;
        if (0..2).any(|i| coded_size[i] < input.size[i]) {
            return Err(Error::invalid(
                "coded dimensions must contain the visible image",
            ));
        }
        let result = self.target(coded_size, PixelFormat::Nv12)?;
        let params = region(input, [0; 4]);
        self.luma.draw(
            &[input],
            &result.texture,
            DXGI_FORMAT_R8_UNORM,
            coded_size,
            params,
        )?;
        self.chroma.draw(
            &[input],
            &result.texture,
            DXGI_FORMAT_R8G8_UNORM,
            [coded_size[0] / 2, coded_size[1] / 2],
            params,
        )?;
        Ok(result)
    }

    /// Convert BT.709 limited-range NV12 to opaque BGRA8 using explicit integer
    /// chroma sampling. Crop the result afterward to remove codec padding.
    pub fn to_bgra(&self, input: &Image) -> Result<Image, Error> {
        self.check(input, PixelFormat::Nv12)?;
        let result = self.target(input.size, PixelFormat::Bgra8)?;
        self.color.draw(
            &[input],
            &result.texture,
            result.format().dxgi(),
            result.size,
            region(input, [0; 4]),
        )?;
        Ok(result)
    }

    /// Render a cropped region of a BT.709 limited-range NV12 image directly
    /// into an existing same-device BGRA8 render target (such as a DXGI
    /// swapchain backbuffer) in a single GPU pass, skipping any intermediate
    /// BGRA8 allocation and copy.
    ///
    /// `origin` is relative to `input.origin()` and may have odd coordinates;
    /// chroma sampling uses exact integer `pixel / 2` matching [`Self::to_bgra`].
    pub fn render_nv12_to_bgra(
        &self,
        input: &Image,
        origin: [u32; 2],
        target: &ID3D11Texture2D,
        size: [u32; 2],
    ) -> Result<(), Error> {
        self.render_nv12_to_bgra_at(input, origin, target, [0, 0], size)
    }

    /// Render a cropped region of a BT.709 limited-range NV12 image directly
    /// into a sub-rectangle at `dst_origin` inside an existing same-device
    /// BGRA8 render target, leaving pixels outside `[dst_origin .. dst_origin + size]`
    /// untouched (e.g. preserving cleared transparent regions around L-shaped popups).
    pub fn render_nv12_to_bgra_at(
        &self,
        input: &Image,
        origin: [u32; 2],
        target: &ID3D11Texture2D,
        dst_origin: [u32; 2],
        size: [u32; 2],
    ) -> Result<(), Error> {
        self.check(input, PixelFormat::Nv12)?;
        PixelFormat::Bgra8.layout(size)?;
        let src_origin = [
            input
                .origin
                .first()
                .copied()
                .unwrap_or(0)
                .checked_add(origin[0])
                .ok_or_else(|| Error::invalid("NV12 render origin overflow"))?,
            input
                .origin
                .get(1)
                .copied()
                .unwrap_or(0)
                .checked_add(origin[1])
                .ok_or_else(|| Error::invalid("NV12 render origin overflow"))?,
        ];
        if (0..2).any(|i| u64::from(origin[i]) + u64::from(size[i]) > u64::from(input.size[i])) {
            return Err(Error::invalid("NV12 render region lies outside the image"));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `target` is a live caller-owned D3D11 texture.
        unsafe { target.GetDesc(&mut desc) };
        // SAFETY: read-only device query on live `target`.
        if unsafe { target.GetDevice() }.graphics("query render target device")? != self.device.raw
        {
            return Err(Error::mismatch());
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || u64::from(dst_origin[0]) + u64::from(size[0]) > u64::from(desc.Width)
            || u64::from(dst_origin[1]) + u64::from(size[1]) > u64::from(desc.Height)
            || desc.SampleDesc.Count != 1
        {
            return Err(Error::invalid(
                "BGRA8 render target format, sample count, or extent mismatch",
            ));
        }
        self.color.draw_at(
            &[input],
            target,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            dst_origin,
            size,
            [
                src_origin[0],
                src_origin[1],
                size[0],
                size[1],
                dst_origin[0],
                dst_origin[1],
                0,
                0,
            ],
        )
    }

    fn alpha_operation(
        &self,
        input: &Image,
        mode: u32,
        alpha: Option<&Image>,
    ) -> Result<Image, Error> {
        self.check(input, PixelFormat::Bgra8)?;
        let mut sources = vec![input];
        let mut options = [mode, 0, 0, 0];
        if let Some(alpha) = alpha {
            self.check(alpha, PixelFormat::R8)?;
            if alpha.size != input.size {
                return Err(Error::invalid("color and alpha dimensions differ"));
            }
            options[1] = alpha.origin[0];
            options[2] = alpha.origin[1];
            sources.push(alpha);
        }
        let format = if mode == 2 {
            PixelFormat::R8
        } else {
            PixelFormat::Bgra8
        };
        let result = self.target(input.size, format)?;
        self.alpha.draw(
            &sources,
            &result.texture,
            format.dxgi(),
            result.size,
            region(input, options),
        )?;
        Ok(result)
    }

    /// Multiply straight BGRA8 RGB by alpha on the GPU, preserving alpha.
    pub fn premultiply(&self, input: &Image) -> Result<Image, Error> {
        self.alpha_operation(input, 0, None)
    }

    /// Divide premultiplied RGB by alpha on the GPU. Zero-alpha RGB becomes
    /// zero; nonzero values saturate to [0, 1]. Alpha itself is preserved.
    pub fn unpremultiply(&self, input: &Image) -> Result<Image, Error> {
        self.alpha_operation(input, 1, None)
    }

    /// Extract the BGRA alpha byte into an owned R8 texture, without CPU readback.
    pub fn extract_alpha(&self, input: &Image) -> Result<Image, Error> {
        self.alpha_operation(input, 2, None)
    }

    /// Replace straight BGRA8's alpha with an equally sized R8 plane and return
    /// premultiplied BGRA8. Both image crops are honored independently.
    pub fn restore_alpha(&self, color: &Image, alpha: &Image) -> Result<Image, Error> {
        self.alpha_operation(color, 3, Some(alpha))
    }

    /// Test whether every alpha value is 255. Accepts BGRA8 or an R8 alpha plane.
    ///
    /// A GPU minimum reduction reads back only one final byte, so fully opaque
    /// frames do not require reading an entire alpha plane. This explicit query
    /// waits for the GPU; it does not queue background work or add a timer.
    pub fn is_opaque(&self, input: &Image) -> Result<bool, Error> {
        if input.device.raw != self.device.raw {
            return Err(Error::mismatch());
        }
        if !matches!(input.format(), PixelFormat::Bgra8 | PixelFormat::R8) {
            return Err(Error::message(
                ErrorKind::UnsupportedFormat,
                "detect opaque image",
                "expected BGRA8 or R8",
            ));
        }
        let mut current = input.clone();
        loop {
            let size = current.size.map(|v| v.div_ceil(16));
            let next = self.target(size, PixelFormat::R8)?;
            self.opaque.draw(
                &[&current],
                &next.texture,
                DXGI_FORMAT_R8_UNORM,
                size,
                region(
                    &current,
                    [u32::from(current.format() == PixelFormat::R8), 0, 0, 0],
                ),
            )?;
            if size == [1, 1] {
                return Ok(next.readback()?[0] == 255);
            }
            current = next;
        }
    }
}

fn region(image: &Image, options: [u32; 4]) -> [u32; 8] {
    [
        image.origin[0],
        image.origin[1],
        image.size[0],
        image.size[1],
        options[0],
        options[1],
        options[2],
        options[3],
    ]
}

fn shader(source: &str, profile: windows::core::PCSTR) -> Result<Vec<u8>, Error> {
    let mut blob = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: source is a live exact-length byte buffer; entry/profile are static C strings.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            s!("main"),
            profile,
            1 << 15,
            0,
            &mut blob,
            Some(&mut errors),
        )
    };
    if let Err(source) = compiled {
        let mut error = Error::native("compile fixed graphics shader", source);
        if let Some(errors) = errors {
            // SAFETY: blob owns its returned byte buffer for this whole expression.
            let detail = unsafe {
                std::slice::from_raw_parts(errors.GetBufferPointer().cast(), errors.GetBufferSize())
            };
            error = error.with_detail(String::from_utf8_lossy(detail).trim_end_matches('\0'));
        }
        return Err(error);
    }
    let blob = output(blob, "compile fixed graphics shader")?;
    // SAFETY: compiled blob owns a valid buffer of GetBufferSize bytes, copied before drop.
    Ok(
        unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
            .to_vec(),
    )
}

struct Renderer {
    device: Arc<Device>,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    rasterizer: ID3D11RasterizerState,
}

impl Renderer {
    fn new(device: Arc<Device>, source: &str) -> Result<Self, Error> {
        // Shader Model 4.0 runs on D3D11 Feature Level 10_0+ (including VM
        // virtual GPUs that do not expose Feature Level 11_0 / SM 5.0).
        let vs = shader(VERTEX, s!("vs_4_0"))?;
        let ps = shader(source, s!("ps_4_0"))?;
        let (mut vertex, mut pixel, mut constants, mut rasterizer) = (None, None, None, None);
        // SAFETY: compiled shader slices and initialized descriptors remain valid throughout each native call.
        unsafe {
            device
                .raw
                .CreateVertexShader(&vs, None, Some(&mut vertex))
                .graphics("create vertex shader")?;
            device
                .raw
                .CreatePixelShader(&ps, None, Some(&mut pixel))
                .graphics("create pixel shader")?;
            device
                .raw
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: 32,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut constants),
                )
                .graphics("create shader constants")?;
            device
                .raw
                .CreateRasterizerState(
                    &D3D11_RASTERIZER_DESC {
                        FillMode: D3D11_FILL_SOLID,
                        CullMode: D3D11_CULL_NONE,
                        DepthClipEnable: true.into(),
                        ..Default::default()
                    },
                    Some(&mut rasterizer),
                )
                .graphics("create rasterizer")?;
        }
        Ok(Self {
            device,
            vertex: output(vertex, "create vertex shader")?,
            pixel: output(pixel, "create pixel shader")?,
            constants: output(constants, "create shader constants")?,
            rasterizer: output(rasterizer, "create rasterizer")?,
        })
    }

    fn draw(
        &self,
        inputs: &[&Image],
        target: &ID3D11Texture2D,
        target_format: DXGI_FORMAT,
        size: [u32; 2],
        constants: [u32; 8],
    ) -> Result<(), Error> {
        self.draw_at(inputs, target, target_format, [0, 0], size, constants)
    }

    fn draw_at(
        &self,
        inputs: &[&Image],
        target: &ID3D11Texture2D,
        target_format: DXGI_FORMAT,
        viewport_origin: [u32; 2],
        size: [u32; 2],
        constants: [u32; 8],
    ) -> Result<(), Error> {
        let mut sources = Vec::new();
        for image in inputs {
            if image.device.raw != self.device.raw {
                return Err(Error::mismatch());
            }
            let formats: &[DXGI_FORMAT] = if image.format() == PixelFormat::Nv12 {
                &[DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM]
            } else {
                &[]
            };
            if formats.is_empty() {
                let mut view = None;
                // SAFETY: the library-owned image is shader-readable, on this device, with one mip/slice.
                unsafe {
                    self.device
                        .raw
                        .CreateShaderResourceView(&image.texture, None, Some(&mut view))
                }
                .graphics("create image shader view")?;
                sources.push(Some(output(view, "create image shader view")?));
            } else {
                for &format in formats {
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
                    // SAFETY: R8/R8G8 select the two supported NV12 planes of a library-owned texture.
                    unsafe {
                        self.device.raw.CreateShaderResourceView(
                            &image.texture,
                            Some(&desc),
                            Some(&mut view),
                        )
                    }
                    .graphics("create NV12 plane shader view")?;
                    sources.push(Some(output(view, "create NV12 plane shader view")?));
                }
            }
        }
        let desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: target_format,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: target was allocated with render-target binding; the format selects a compatible native plane.
        unsafe {
            self.device
                .raw
                .CreateRenderTargetView(target, Some(&desc), Some(&mut view))
        }
        .graphics("create render target plane")?;
        let view = output(view, "create render target plane")?;
        {
            // Hold ID3D10Multithread strictly across immediate-context command
            // recording; resource view creation and GetDeviceRemovedReason are
            // free-threaded on ID3D11Device.
            let _guard = self.device.lock();
            let c = &self.device.context;
            // SAFETY: all bindings are live same-device resources, constants are 32 bytes,
            // and the full-screen triangle covers the selected target plane exactly.
            unsafe {
                c.ClearState();
                c.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
                c.VSSetShader(&self.vertex, None);
                c.PSSetShader(&self.pixel, None);
                c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
                c.PSSetShaderResources(0, Some(&sources));
                c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                c.RSSetState(&self.rasterizer);
                c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: viewport_origin[0] as f32,
                    TopLeftY: viewport_origin[1] as f32,
                    Width: size[0] as f32,
                    Height: size[1] as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                c.OMSetRenderTargets(Some(&[Some(view)]), None);
                c.Draw(3, 0);
                c.ClearState();
            }
        }
        self.device.check_status()
    }
}
