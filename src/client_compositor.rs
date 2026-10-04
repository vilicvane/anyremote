//! Premultiplied client pixels composed by DWM, underneath its native frame.
//! No presentation timer: each invalidation uploads one complete current image.
use anyhow::{Context, Result};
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
    swap: IDXGISwapChain1,
    // Retain the tree for the entire HWND lifetime.
    _device: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    size: [i32; 2],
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
            let context = context.context("missing composition context")?;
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
            let swap = factory.CreateSwapChainForComposition(&device, &desc, None)?;
            let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = composition.CreateTargetForHwnd(hwnd, true)?;
            let visual = composition.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            composition.Commit()?;
            Ok(Self {
                context,
                swap,
                _device: composition,
                _target: target,
                _visual: visual,
                size,
            })
        }
    }
    fn upload(&mut self, pixels: &[u8], size: [i32; 2]) -> Result<ID3D11Texture2D> {
        anyhow::ensure!(size[0] > 0 && size[1] > 0, "empty composition image");
        anyhow::ensure!(
            pixels.len() == size[0] as usize * size[1] as usize * 4,
            "composition byte count differs from dimensions"
        );
        unsafe {
            if size != self.size {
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{Win32::UI::WindowsAndMessaging::*, core::w};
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
