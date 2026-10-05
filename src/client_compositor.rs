//! Premultiplied client pixels composed by DWM, underneath its native frame.
//! No presentation timer: each invalidation uploads one complete current image.
use anyhow::{Context, Result};
use anyremote_probe::gpu_video::{Device, Image, Renderer};
use anyremote_probe::presentation_feedback::{Feedback, Observer, Submission};
use std::sync::Arc;
use std::time::Instant;
use windows::{
    Win32::{
        Foundation::{HMODULE, HWND},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

pub struct Compositor {
    context: ID3D11DeviceContext,
    gpu: Arc<Device>,
    renderer: Renderer,
    swap: IDXGISwapChain1,
    // Retain the tree for the entire HWND lifetime.
    _device: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    size: [i32; 2],
    observer: Option<Observer>,
    present_started: Instant,
}
impl Compositor {
    pub fn new(hwnd: HWND, size: [i32; 2]) -> Result<Self> {
        unsafe {
            let mut device = None;
            let mut context = None;
            let create = |kind, device: &mut _, context: &mut _| {
                D3D11CreateDevice(
                    None,
                    kind,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(device),
                    None,
                    Some(context),
                )
            };
            if create(D3D_DRIVER_TYPE_HARDWARE, &mut device, &mut context).is_err() {
                device = None;
                context = None;
                create(D3D_DRIVER_TYPE_WARP, &mut device, &mut context)
                    .context("create composition device")?;
            }
            let device = device.context("missing composition device")?;
            let _context = context.context("missing composition context")?;
            Self::with_device(hwnd, size, Device::from_raw(device)?)
        }
    }
    pub fn with_device(hwnd: HWND, size: [i32; 2], gpu: Arc<Device>) -> Result<Self> {
        unsafe {
            let device = &gpu.raw;
            let context = gpu.context.clone();
            let dxgi: IDXGIDevice = device.cast()?;
            dxgi.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size[0] as u32,
                Height: size[1] as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                ..Default::default()
            };
            let swap = factory.CreateSwapChainForComposition(device, &desc, None)?;
            let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = composition.CreateTargetForHwnd(hwnd, true)?;
            let visual = composition.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            composition.Commit()?;
            Ok(Self {
                context,
                renderer: Renderer::new(gpu.clone(), COMPOSITE)?,
                gpu,
                swap,
                _device: composition,
                _target: target,
                _visual: visual,
                size,
                observer: None,
                present_started: Instant::now(),
            })
        }
    }
    pub fn uses(&self, image: &Image) -> bool {
        self.gpu.raw == image.device.raw
    }
    pub fn observe(
        &mut self,
        mut submission: Submission,
        origin: Instant,
        sink: Arc<dyn Fn(Feedback) + Send + Sync>,
    ) -> Result<()> {
        if self.observer.is_none() {
            self.observer = Some(Observer::new(self.swap.clone(), origin, sink)?);
        }
        submission.submit_us = self
            .present_started
            .saturating_duration_since(origin)
            .as_micros() as u64;
        self.observer.as_ref().unwrap().submit(submission);
        Ok(())
    }
    pub fn reset_feedback(&self) {
        if let Some(observer) = &self.observer {
            observer.reset();
        }
    }
    pub fn present_gpu(
        &mut self,
        image: &Image,
        size: [i32; 2],
        view: [i32; 4],
        strip_y: i32,
        status: &[u8],
    ) -> Result<()> {
        let _buffer = self.compose_gpu(image, size, view, strip_y, status)?;
        self.present_started = Instant::now();
        unsafe {
            self.swap
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .context("present GPU client image")?;
        }
        Ok(())
    }
    fn compose_gpu(
        &mut self,
        image: &Image,
        size: [i32; 2],
        view: [i32; 4],
        strip_y: i32,
        status: &[u8],
    ) -> Result<ID3D11Texture2D> {
        anyhow::ensure!(
            self.uses(image)
                && size[0] > 0
                && size[1] > 0
                && strip_y >= 0
                && strip_y < size[1]
                && view[0] >= 0
                && view[1] >= 0
                && view[2] > 0
                && view[3] > 0
                && i64::from(view[0]) + i64::from(view[2]) <= i64::from(size[0])
                && i64::from(view[1]) + i64::from(view[3]) <= i64::from(size[1]),
            "Invalid GPU composition"
        );
        let _guard = self.gpu.lock();
        unsafe {
            if size != self.size {
                self.reset_feedback();
                self.swap.ResizeBuffers(
                    0,
                    size[0] as u32,
                    size[1] as u32,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.size = size;
            }
            let strip = self.gpu.upload(
                status,
                [size[0] as u32, (size[1] - strip_y) as u32],
                DXGI_FORMAT_B8G8R8A8_UNORM,
                size[0] as u32 * 4,
            )?;
            let buffer: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            self.renderer.draw(
                &[image.clone(), strip],
                std::slice::from_ref(&buffer),
                size.map(|v| v as u32),
                [
                    view[0] as u32,
                    view[1] as u32,
                    view[2] as u32,
                    view[3] as u32,
                    image.size[0],
                    image.size[1],
                    strip_y as u32,
                    image.origin[0] | image.origin[1] << 16,
                ],
            )?;
            Ok(buffer)
        }
    }
    fn upload(&mut self, pixels: &[u8], size: [i32; 2]) -> Result<ID3D11Texture2D> {
        anyhow::ensure!(size[0] > 0 && size[1] > 0, "empty composition image");
        anyhow::ensure!(
            pixels.len() == size[0] as usize * size[1] as usize * 4,
            "composition byte count differs from dimensions"
        );
        let _guard = self.gpu.lock();
        unsafe {
            if size != self.size {
                self.reset_feedback();
                self.swap.ResizeBuffers(
                    0,
                    size[0] as u32,
                    size[1] as u32,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.size = size;
            }
            let buffer: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            self.context.UpdateSubresource(
                &buffer,
                0,
                None,
                pixels.as_ptr().cast(),
                size[0] as u32 * 4,
                0,
            );
            Ok(buffer)
        }
    }
    pub fn present(&mut self, pixels: &[u8], size: [i32; 2]) -> Result<()> {
        let _buffer = self.upload(pixels, size)?;
        self.present_started = Instant::now();
        unsafe {
            // No added vsync wait or fixed frame pacing.
            self.swap
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .context("present client image")?;
        }
        Ok(())
    }
}

pub fn device_lost(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<windows::core::Error>())
        .any(|e| e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET)
}

const COMPOSITE: &str = r#"
Texture2D<float4> image:register(t0); Texture2D<float4> status:register(t1);
cbuffer Params:register(b0){uint4 view;uint4 source;};
float4 main(float4 pos:SV_Position):SV_Target {
 uint2 p=uint2(pos.xy);
 if(p.y>=source.z)return status.Load(int3(p.x,p.y-source.z,0));
 if(all(p>=view.xy)&&all(p<view.xy+view.zw)) {
  uint2 origin=uint2(source.w&65535,source.w>>16);
  uint2 q=origin+(p-view.xy)*source.xy/view.zw;
  return image.Load(int3(q,0));
 }
 return float4(24.0/255,27.0/255,35.0/255,1);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{Win32::UI::WindowsAndMessaging::*, core::w};
    #[test]
    fn gpu_image_crop_alpha_status_and_resize_retain_every_pixel() {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                w!("STATIC"),
                w!("Hidden GPU composition"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                80,
                80,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let result = std::panic::catch_unwind(|| {
                let mut c = Compositor::new(hwnd, [3, 3]).unwrap();
                let source: Vec<u8> = (0..16)
                    .flat_map(|i| [i * 3, i * 2, i, if i % 2 == 0 { 128 } else { 255 }])
                    .collect();
                let uploaded = c
                    .gpu
                    .upload(&source, [4, 4], DXGI_FORMAT_B8G8R8A8_UNORM, 16)
                    .unwrap();
                assert!(
                    c.gpu
                        .upload(&source, [4, 16], DXGI_FORMAT_B8G8R8A8_UNORM, 4)
                        .is_err()
                );
                assert!(uploaded.crop([3, 3], [2, 2]).is_err());
                let image = uploaded.crop([1, 1], [2, 2]).unwrap();
                for scale in [1, 2, 1] {
                    let size = [2 * scale, 2 * scale + 1];
                    let status = [19u8, 23, 29, 255].repeat(size[0] as usize);
                    let rendered = c
                        .compose_gpu(
                            &image,
                            size,
                            [0, 0, 2 * scale, 2 * scale],
                            2 * scale,
                            &status,
                        )
                        .unwrap();
                    let owned =
                        Image::copy_from(c.gpu.clone(), &rendered, 0, size.map(|n| n as u32))
                            .unwrap();
                    let actual = owned.read().unwrap();
                    for y in 0..2 * scale {
                        for x in 0..2 * scale {
                            let a = ((y * size[0] + x) * 4) as usize;
                            let b = (((y / scale + 1) * 4 + x / scale + 1) * 4) as usize;
                            assert_eq!(&actual[a..a + 4], &source[b..b + 4]);
                        }
                    }
                    assert_eq!(&actual[actual.len() - status.len()..], &status);
                    drop(rendered);
                    c.present_gpu(
                        &image,
                        size,
                        [0, 0, 2 * scale, 2 * scale],
                        2 * scale,
                        &status,
                    )
                    .unwrap();
                }
            });
            DestroyWindow(hwnd).unwrap();
            result.unwrap();
        }
    }
    #[test]
    fn native_composition_upload_keeps_alpha_edges_and_resizes() {
        unsafe {
            // Never shown or activated; exercises the actual D3D/DComp resources.
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                w!("STATIC"),
                w!("Hidden composition test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                80,
                80,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let result = std::panic::catch_unwind(|| {
                let mut c = Compositor::new(hwnd, [3, 2]).unwrap();
                for size in [[3, 2], [5, 4], [3, 2]] {
                    let mut pixels = vec![0; size[0] as usize * size[1] as usize * 4];
                    pixels[..4].copy_from_slice(&[0, 0, 64, 128]);
                    let last = pixels.len() - 4;
                    pixels[last..].copy_from_slice(&[17, 29, 43, 255]);
                    let uploaded = c.upload(&pixels, size).unwrap();
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    uploaded.GetDesc(&mut desc);
                    desc.Usage = D3D11_USAGE_STAGING;
                    desc.BindFlags = 0;
                    desc.MiscFlags = 0;
                    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                    let device = c.context.GetDevice().unwrap();
                    let mut staging = None;
                    device
                        .CreateTexture2D(&desc, None, Some(&mut staging))
                        .unwrap();
                    let staging = staging.unwrap();
                    c.context.CopyResource(&staging, &uploaded);
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    c.context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .unwrap();
                    let mut actual = Vec::new();
                    for row in 0..size[1] as usize {
                        actual.extend_from_slice(std::slice::from_raw_parts(
                            mapped
                                .pData
                                .cast::<u8>()
                                .add(row * mapped.RowPitch as usize),
                            size[0] as usize * 4,
                        ));
                    }
                    c.context.Unmap(&staging, 0);
                    assert_eq!(
                        actual, pixels,
                        "GPU must retain transparent and far-edge pixels"
                    );
                    drop(uploaded);
                    c.present(&pixels, size).unwrap();
                }
            });
            DestroyWindow(hwnd).unwrap();
            result.unwrap();
        }
    }
}
