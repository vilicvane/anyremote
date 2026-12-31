//! Host-private composition of one application's captured window family.
//!
//! Input images are premultiplied BGRA8, ordered from front to back, and remain
//! on their shared device. The output owns its pixels so the scratch target can
//! be reused while an earlier encoded frame is still in flight.

use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::{Device, Image, PixelFormat};
use std::sync::Arc;
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, Fxc::D3DCompile, ID3DBlob},
        Direct3D11::*,
        Dxgi::Common::DXGI_SAMPLE_DESC,
    },
    core::{PCSTR, s},
};

pub(crate) const MAX_DIMENSION: u32 = 16_384;
pub(crate) const MAX_BYTES: u64 = 256 * 1024 * 1024;
const VERTEX: &str =
    "float4 main(uint id:SV_VertexID):SV_Position { return float4(id==2?3:-1,id==1?-3:1,0,1); }";
const PIXEL: &str = r#"
Texture2D<float4> image:register(t0);
cbuffer Params:register(b0) { int4 offsets; };
float4 main(float4 pos:SV_Position):SV_Target {
 return image.Load(int3(int2(pos.xy)-offsets.zw+offsets.xy,0));
}
"#;

struct Target {
    size: [u32; 2],
    texture: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
}

pub(crate) struct Compositor {
    device: Arc<Device>,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    rasterizer: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    target: Option<Target>,
}

const VERTEX_PROFILE: PCSTR = s!("vs_4_0");
const PIXEL_PROFILE: PCSTR = s!("ps_4_0");

impl Compositor {
    pub(crate) fn new(device: Arc<Device>) -> Result<Self> {
        // Shader Model 4.0 runs on D3D11 Feature Level 10_0+ (avoiding
        // E_INVALIDARG 0x80070057 on VM virtual GPUs below Feature Level 11_0).
        let vertex_code = shader(VERTEX, VERTEX_PROFILE)?;
        let pixel_code = shader(PIXEL, PIXEL_PROFILE)?;
        let (mut vertex, mut pixel, mut constants, mut rasterizer, mut blend) =
            (None, None, None, None, None);
        // SAFETY: shader byte slices and fully initialized descriptors outlive each native call.
        unsafe {
            device
                .raw()
                .CreateVertexShader(&vertex_code, None, Some(&mut vertex))
                .context("create family compositor vertex shader")?;
            device
                .raw()
                .CreatePixelShader(&pixel_code, None, Some(&mut pixel))
                .context("create family compositor pixel shader")?;
            device
                .raw()
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: 16,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut constants),
                )
                .context("create family compositor constants")?;
            device
                .raw()
                .CreateRasterizerState(
                    &D3D11_RASTERIZER_DESC {
                        FillMode: D3D11_FILL_SOLID,
                        CullMode: D3D11_CULL_NONE,
                        DepthClipEnable: true.into(),
                        ..Default::default()
                    },
                    Some(&mut rasterizer),
                )
                .context("create family compositor rasterizer")?;
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            device
                .raw()
                .CreateBlendState(&blend_desc, Some(&mut blend))
                .context("create premultiplied family blend state")?;
        }
        Ok(Self {
            device,
            vertex: vertex.context("compositor vertex shader was null")?,
            pixel: pixel.context("compositor pixel shader was null")?,
            constants: constants.context("compositor constant buffer was null")?,
            rasterizer: rasterizer.context("compositor rasterizer was null")?,
            blend: blend.context("compositor blend state was null")?,
            target: None,
        })
    }

    /// Composite front-to-back layers at physical screen origins. No scaling,
    /// CPU readback, or change to the source textures occurs. Pipeline bindings
    /// are cleared before leaving the shared immediate-context guard.
    pub(crate) fn compose(&mut self, layers: &[(Image, [i32; 2])]) -> Result<(Image, [i32; 2])> {
        self.compose_with_feedback(layers, None)
    }

    /// Feedback is painted last, clipped to the existing canvas in screen
    /// coordinates. A desktop-sized transparent plane must not resize the view.
    pub(crate) fn compose_with_feedback(
        &mut self,
        layers: &[(Image, [i32; 2])],
        feedback: Option<(&Image, [i32; 2])>,
    ) -> Result<(Image, [i32; 2])> {
        let max_dimension = self.device.max_texture_dimension().min(MAX_DIMENSION);
        let (size, origin) = bounds(
            layers.iter().map(|(image, origin)| (image.size(), *origin)),
            max_dimension,
        )?;
        let clipped = match feedback {
            Some((image, position)) => clip_layer(image, position, size, origin)?,
            None => None,
        };
        let ordered = || clipped.iter().chain(layers);
        for (image, _) in ordered() {
            ensure!(
                image.device().raw() == self.device.raw(),
                "family layer belongs to a different graphics device"
            );
            ensure!(
                image.format() == PixelFormat::Bgra8,
                "family compositor requires premultiplied BGRA8"
            );
        }
        self.device.check_status()?;
        if clipped.is_none()
            && let [(image, _)] = layers
        {
            return Ok((image.clone(), origin));
        }
        if self
            .target
            .as_ref()
            .is_none_or(|target| target.size != size)
        {
            self.target = Some(self.create_target(size)?);
        }
        let target = self.target.as_ref().context("missing compositor target")?;
        let mut views = Vec::with_capacity(layers.len() + usize::from(clipped.is_some()));
        for (image, _) in ordered() {
            let mut view = None;
            // SAFETY: Image guarantees a shader-readable, single-slice texture on the checked device.
            unsafe {
                self.device
                    .raw()
                    .CreateShaderResourceView(image.texture(), None, Some(&mut view))
            }
            .context("create family layer view")?;
            views.push(view.context("family layer view was null")?);
        }
        self.device.with_context(|context| {
            // SAFETY: all resources are live and on this device. Each viewport
            // clips its full-screen triangle to one layer, and Load samples the
            // corresponding checked Image crop. Constants contain exactly 16 bytes.
            unsafe {
                context.ClearState();
                context.ClearRenderTargetView(&target.view, &[0.0; 4]);
                context.VSSetShader(&self.vertex, None);
                context.PSSetShader(&self.pixel, None);
                context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.RSSetState(&self.rasterizer);
                context.OMSetBlendState(&self.blend, None, u32::MAX);
                context.OMSetRenderTargets(Some(&[Some(target.view.clone())]), None);
                for ((image, position), view) in ordered().rev().zip(views.iter().rev()) {
                    // The bounded union guarantees nonnegative offsets <= 16384.
                    let offset = [
                        (i64::from(position[0]) - i64::from(origin[0])) as i32,
                        (i64::from(position[1]) - i64::from(origin[1])) as i32,
                    ];
                    let constants = [
                        image.origin()[0] as i32,
                        image.origin()[1] as i32,
                        offset[0],
                        offset[1],
                    ];
                    context.UpdateSubresource(
                        &self.constants,
                        0,
                        None,
                        constants.as_ptr().cast(),
                        0,
                        0,
                    );
                    context.PSSetShaderResources(0, Some(&[Some(view.clone())]));
                    context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                        TopLeftX: offset[0] as f32,
                        TopLeftY: offset[1] as f32,
                        Width: image.size()[0] as f32,
                        Height: image.size()[1] as f32,
                        MaxDepth: 1.0,
                        ..Default::default()
                    }]));
                    context.Draw(3, 0);
                }
                context.ClearState();
            }
        });
        self.device.check_status()?;
        Ok((
            Image::copy_from(self.device.clone(), &target.texture, 0, size)?,
            origin,
        ))
    }

    fn create_target(&self, size: [u32; 2]) -> Result<Target> {
        let mut texture = None;
        // SAFETY: positive bounded dimensions and supported BGRA8 produce a single renderable texture.
        unsafe {
            self.device.raw().CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size[0],
                    Height: size[1],
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: PixelFormat::Bgra8.dxgi(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )
        }
        .context("create family compositor target")?;
        let texture = texture.context("family compositor target was null")?;
        let mut view = None;
        // SAFETY: the target was created with the render-target binding and its own BGRA8 format.
        unsafe {
            self.device
                .raw()
                .CreateRenderTargetView(&texture, None, Some(&mut view))
        }
        .context("create family compositor target view")?;
        Ok(Target {
            size,
            texture,
            view: view.context("family compositor target view was null")?,
        })
    }
}

pub(crate) fn clip_layer(
    image: &Image,
    position: [i32; 2],
    canvas_size: [u32; 2],
    canvas_origin: [i32; 2],
) -> Result<Option<(Image, [i32; 2])>> {
    let mut origin = [0; 2];
    let mut offset = [0; 2];
    let mut size = [0; 2];
    for axis in 0..2 {
        let start = i64::from(position[axis]);
        let canvas_start = i64::from(canvas_origin[axis]);
        let left = start.max(canvas_start);
        let right = (start + i64::from(image.size()[axis]))
            .min(canvas_start + i64::from(canvas_size[axis]));
        if right <= left {
            return Ok(None);
        }
        origin[axis] = left as i32;
        offset[axis] = (left - start) as u32;
        size[axis] = (right - left) as u32;
    }
    Ok(Some((image.crop(offset, size)?, origin)))
}

fn bounds(
    layers: impl Iterator<Item = ([u32; 2], [i32; 2])>,
    max_dimension: u32,
) -> Result<([u32; 2], [i32; 2])> {
    let mut minimum = [i64::MAX; 2];
    let mut maximum = [i64::MIN; 2];
    for (size, origin) in layers {
        ensure!(size.iter().all(|value| *value > 0), "empty family layer");
        for axis in 0..2 {
            minimum[axis] = minimum[axis].min(i64::from(origin[axis]));
            maximum[axis] = maximum[axis].max(i64::from(origin[axis]) + i64::from(size[axis]));
        }
    }
    ensure!(minimum[0] != i64::MAX, "cannot compose an empty family");
    let mut size = [0; 2];
    for axis in 0..2 {
        let length = maximum[axis] - minimum[axis];
        ensure!(
            (1..=i64::from(max_dimension)).contains(&length),
            "family canvas exceeds {max_dimension} pixels on an axis"
        );
        ensure!(
            maximum[axis] <= i64::from(i32::MAX),
            "family canvas exceeds physical screen coordinate range"
        );
        size[axis] = length as u32;
    }
    ensure!(
        u64::from(size[0]) * u64::from(size[1]) * 4 <= MAX_BYTES,
        "family canvas exceeds 256 MiB"
    );
    Ok((size, [minimum[0] as i32, minimum[1] as i32]))
}

fn shader(source: &str, profile: PCSTR) -> Result<Vec<u8>> {
    let (mut blob, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
    // SAFETY: fixed shader source and profile strings remain valid for synchronous compilation.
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
    if let Err(error) = compiled {
        let detail = errors.map(|errors| {
            // SAFETY: the COM blob owns its buffer until the error text has been copied.
            let bytes = unsafe {
                std::slice::from_raw_parts(errors.GetBufferPointer().cast(), errors.GetBufferSize())
            };
            String::from_utf8_lossy(bytes)
                .trim_end_matches('\0')
                .to_owned()
        });
        return Err(anyhow::Error::new(error).context(format!(
            "compile family compositor shader: {}",
            detail.as_deref().unwrap_or("no compiler detail")
        )));
    }
    let blob = blob.context("family compositor shader was null")?;
    // SAFETY: the compiled blob owns the entire returned slice until it is copied.
    Ok(
        unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
            .to_vec(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_windows_graphics::DevicePolicy;

    fn solid(device: &Arc<Device>, size: [u32; 2], pixel: [u8; 4]) -> Image {
        let bytes = pixel.repeat((size[0] * size[1]) as usize);
        device
            .upload(PixelFormat::Bgra8, size, &bytes, size[0] * 4)
            .unwrap()
    }

    fn pixel(image: &Image, x: usize, y: usize) -> [u8; 4] {
        let bytes = image.readback().unwrap();
        let start = (y * image.size()[0] as usize + x) * 4;
        bytes[start..start + 4].try_into().unwrap()
    }

    #[test]
    fn visual_feedback_is_clipped_and_does_not_persist_on_a_static_family() {
        let device = Device::new(DevicePolicy::Warp).unwrap();
        let mut compositor = Compositor::new(device.clone()).unwrap();
        let family = [(solid(&device, [2, 2], [255, 0, 0, 255]), [-1, -2])];
        let mut data = vec![0; 5 * 4 * 4];
        // Two pixels in a much larger transparent broker surface.
        data[48..52].copy_from_slice(&[0, 0, 128, 128]);
        data[52..56].copy_from_slice(&[0, 255, 0, 255]);
        let overlay = device
            .upload(PixelFormat::Bgra8, [5, 4], &data, 20)
            .unwrap();
        for (position, expected) in [
            (Some([-3, -4]), [127, 0, 128, 255]),
            (Some([-4, -4]), [0, 255, 0, 255]),
            (Some([9, 10]), [255, 0, 0, 255]),
            (None, [255, 0, 0, 255]),
        ] {
            let (frame, origin) = compositor
                .compose_with_feedback(&family, position.map(|p| (&overlay, p)))
                .unwrap();
            assert_eq!((origin, frame.size()), ([-1, -2], [2, 2]));
            assert_eq!(pixel(&frame, 0, 0), expected);
        }
    }

    #[test]
    fn union_rejects_unbounded_sparse_or_overflowing_canvases() {
        assert!(bounds([].into_iter(), MAX_DIMENSION).is_err());
        assert!(bounds([([0, 1], [0, 0])].into_iter(), MAX_DIMENSION).is_err());
        assert!(
            bounds(
                [([1, 1], [0, 0]), ([1, 1], [16_384, 0])].into_iter(),
                MAX_DIMENSION
            )
            .is_err()
        );
        assert!(bounds([([16_384, 16_384], [0, 0])].into_iter(), MAX_DIMENSION).is_err());
        assert!(bounds([([2, 1], [i32::MAX, 0])].into_iter(), MAX_DIMENSION).is_err());
        // FL 10_x devices cap 2D textures at 8192px per axis.
        assert!(bounds([([1, 1], [0, 0]), ([1, 1], [8_192, 0])].into_iter(), 8_192).is_err());
        assert_eq!(
            bounds([([1, 1], [0, 0]), ([1, 1], [8_191, 0])].into_iter(), 8_192).unwrap(),
            ([8_192, 1], [0, 0])
        );
        assert_eq!(
            bounds(
                [([2, 3], [-7, -4]), ([1, 2], [2, 1])].into_iter(),
                MAX_DIMENSION
            )
            .unwrap(),
            ([10, 7], [-7, -4])
        );
    }

    #[test]
    fn gpu_preserves_layer_order_premultiplied_alpha_and_transparent_gaps() {
        let device = Device::new(DevicePolicy::Warp).unwrap();
        let mut compositor = Compositor::new(device.clone()).unwrap();
        let red = solid(&device, [2, 2], [0, 0, 128, 128]);
        let blue = solid(&device, [2, 2], [255, 0, 0, 255]);
        let (image, origin) = compositor
            .compose(&[(red.clone(), [-1, 0]), (blue.clone(), [-2, -1])])
            .unwrap();
        assert_eq!(origin, [-2, -1]);
        assert_eq!(image.size(), [3, 3]);
        assert_eq!(pixel(&image, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&image, 1, 1), [127, 0, 128, 255]);
        assert_eq!(pixel(&image, 2, 2), [0, 0, 128, 128]);
        assert_eq!(pixel(&image, 0, 2), [0; 4]);
        let (next, _) = compositor
            .compose(&[(blue, [-2, -1]), (red, [-1, 0])])
            .unwrap();
        assert_eq!(pixel(&next, 1, 1), [255, 0, 0, 255]);
        // Reusing the scratch target must not overwrite an earlier output.
        assert_eq!(pixel(&image, 1, 1), [127, 0, 128, 255]);
    }

    #[test]
    fn gpu_samples_image_crop_and_clears_reused_target() {
        let device = Device::new(DevicePolicy::Warp).unwrap();
        let mut compositor = Compositor::new(device.clone()).unwrap();
        let source = device
            .upload(
                PixelFormat::Bgra8,
                [2, 2],
                &[0, 0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 255, 0, 0, 255, 255],
                8,
            )
            .unwrap();
        let cropped = source.crop([1, 0], [1, 2]).unwrap();
        let transparent = solid(&device, [2, 2], [0; 4]);
        let (image, _) = compositor
            .compose(&[(cropped, [1, 0]), (transparent.clone(), [0, 0])])
            .unwrap();
        assert_eq!(pixel(&image, 1, 0), [0, 255, 0, 255]);
        assert_eq!(pixel(&image, 1, 1), [0, 0, 255, 255]);
        let (cleared, _) = compositor
            .compose(&[(transparent.clone(), [0, 0]), (transparent, [0, 0])])
            .unwrap();
        assert_eq!(cleared.readback().unwrap(), vec![0; 16]);
    }

    #[test]
    fn refuses_foreign_device_and_non_bgra_layers_even_for_one_image() {
        let device = Device::new(DevicePolicy::Warp).unwrap();
        let mut compositor = Compositor::new(device.clone()).unwrap();
        let foreign = Device::new(DevicePolicy::Warp).unwrap();
        assert!(
            compositor
                .compose(&[(solid(&foreign, [1, 1], [0; 4]), [0, 0])])
                .is_err()
        );
        let alpha = device.upload(PixelFormat::R8, [1, 1], &[255], 1).unwrap();
        assert!(compositor.compose(&[(alpha, [0, 0])]).is_err());
    }

    #[test]
    fn compositor_shaders_load_on_feature_level_10_0_device() {
        use windows::Win32::{
            Foundation::HMODULE,
            Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0},
                Dxgi::IDXGIAdapter,
            },
        };

        let (mut raw, mut context) = (None, None);
        let levels = [D3D_FEATURE_LEVEL_10_0];
        // SAFETY: explicit Feature Level 10_0 WARP device reproduces VM adapters below FL 11_0.
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut raw),
                None,
                Some(&mut context),
            )
        }
        .unwrap();
        let raw = raw.unwrap();
        let vertex_code = shader(VERTEX, VERTEX_PROFILE).unwrap();
        let pixel_code = shader(PIXEL, PIXEL_PROFILE).unwrap();
        let (mut vertex, mut pixel) = (None, None);
        // SAFETY: compiled shader byte slices outlive CreateVertexShader / CreatePixelShader.
        unsafe {
            raw.CreateVertexShader(&vertex_code, None, Some(&mut vertex))
                .expect("compositor vertex shader must load on FL 10_0");
            raw.CreatePixelShader(&pixel_code, None, Some(&mut pixel))
                .expect("compositor pixel shader must load on FL 10_0");
        }
        assert!(vertex.is_some() && pixel.is_some());
    }
}
