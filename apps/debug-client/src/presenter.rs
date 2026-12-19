use crate::{viewer::Viewer, viewport::Crop};
use anyhow::{Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_graphics::{Device, Image, PixelFormat};
use std::sync::Arc;
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D11::{D3D11_BOX, ID3D11Texture2D},
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

#[derive(Default)]
pub(crate) struct Presenters {
    root: Option<Presenter>,
    popup: Option<Presenter>,
}

impl Presenters {
    pub fn present(&mut self, viewer: &Viewer, header: &VideoHeader, image: &Image) -> Result<()> {
        let root = viewer.source_crop(header);
        viewer.sync_remote_driven_frame(header, root);
        let popup = viewer.popup_window(header, root)?;
        if let Some((hwnd, layout)) = &popup {
            Presenter::draw(&mut self.popup, *hwnd, image, layout.crop)?;
        }
        Presenter::draw(&mut self.root, viewer.surface_hwnd(), image, root)?;
        viewer.set_picture(header, root, popup.map(|(_, layout)| layout))
    }
}

/// A view of one decoded BGRA image on its original device.
struct Presenter {
    device: Arc<Device>,
    swap: IDXGISwapChain1,
    size: [u32; 2],
}

impl Presenter {
    fn draw(slot: &mut Option<Self>, hwnd: HWND, image: &Image, crop: Crop) -> Result<()> {
        let output = match slot {
            Some(existing) => existing,
            None => slot.insert(Self::new(image.device().clone(), hwnd, crop.size)?),
        };
        output.present(image, crop)
    }

    fn new(device: Arc<Device>, hwnd: HWND, size: [u32; 2]) -> Result<Self> {
        let dxgi: IDXGIDevice = device.raw().cast()?;
        // SAFETY: the device and live demo HWND outlive this swapchain.
        let swap = unsafe {
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let swap = factory.CreateSwapChainForHwnd(
                device.raw(),
                hwnd,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: size[0],
                    Height: size[1],
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                },
                None,
                None,
            )?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            swap
        };
        Ok(Self { device, swap, size })
    }

    fn present(&mut self, image: &Image, crop: Crop) -> Result<()> {
        ensure!(
            image.format() == PixelFormat::Bgra8 && image.device().raw() == self.device.raw(),
            "presenter device/format mismatch"
        );
        // SAFETY: no buffer reference escapes this method; resize occurs before GetBuffer.
        unsafe {
            if self.size != crop.size {
                self.swap.ResizeBuffers(
                    0,
                    crop.size[0],
                    crop.size[1],
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.size = crop.size;
            }
            let buffer: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let origin = [
                image.origin()[0] + crop.origin[0],
                image.origin()[1] + crop.origin[1],
            ];
            let region = D3D11_BOX {
                left: origin[0],
                top: origin[1],
                right: origin[0] + self.size[0],
                bottom: origin[1] + self.size[1],
                back: 1,
                ..Default::default()
            };
            self.device.with_context(|context| {
                context.CopySubresourceRegion(
                    &buffer,
                    0,
                    0,
                    0,
                    0,
                    image.texture(),
                    image.subresource(),
                    Some(&region),
                )
            });
            self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }
}
