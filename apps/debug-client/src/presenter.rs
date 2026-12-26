use crate::{viewer::Viewer, viewport::Crop};
use anyhow::{Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_graphics::{ColorConverter, Device, Image, PixelFormat};
use std::sync::Arc;
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D11::{D3D11_BOX, ID3D11Texture2D},
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

#[derive(Default)]
pub(crate) struct Presenters {
    root: Option<Presenter>,
    popup: Option<Presenter>,
    converter: Option<ColorConverter>,
}

impl Presenters {
    pub fn present(&mut self, viewer: &Viewer, header: &VideoHeader, image: &Image) -> Result<()> {
        let root = viewer.source_crop(header);
        viewer.sync_remote_driven_frame(header, root);
        let popup = viewer.popup_window(header, root)?;
        if let Some((hwnd, layout)) = &popup {
            Presenter::draw(
                &mut self.popup,
                &mut self.converter,
                *hwnd,
                image,
                layout.crop,
                false,
            )?;
        }
        let alpha_composed = viewer.is_alpha_composed();
        let root_hwnd = if alpha_composed {
            viewer.hwnd()
        } else {
            viewer.surface_hwnd()
        };
        Presenter::draw(
            &mut self.root,
            &mut self.converter,
            root_hwnd,
            image,
            root,
            alpha_composed,
        )?;
        viewer.set_picture(header, root, popup.map(|(_, layout)| layout))
    }
}

struct CompositionTarget {
    device: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
}

/// A view of one decoded NV12 or BGRA8 image on its original device.
struct Presenter {
    device: Arc<Device>,
    swap: IDXGISwapChain1,
    composition: Option<CompositionTarget>,
    flags: DXGI_SWAP_CHAIN_FLAG,
    allow_tearing: bool,
    size: [u32; 2],
}

impl Presenter {
    fn draw(
        slot: &mut Option<Self>,
        converter: &mut Option<ColorConverter>,
        hwnd: HWND,
        image: &Image,
        crop: Crop,
        alpha_composed: bool,
    ) -> Result<()> {
        let output = match slot {
            Some(existing) if existing.composition.is_some() == alpha_composed => existing,
            _ => slot.insert(if alpha_composed {
                Self::new_composition(image.device().clone(), hwnd, crop.size)?
            } else {
                Self::new_hwnd(image.device().clone(), hwnd, crop.size)?
            }),
        };
        output.present(image, crop, converter)
    }

    fn new_hwnd(device: Arc<Device>, hwnd: HWND, size: [u32; 2]) -> Result<Self> {
        let dxgi: IDXGIDevice = device.raw().cast()?;
        // SAFETY: the device and live viewer HWND outlive this swapchain.
        let (swap, flags, allow_tearing) = unsafe {
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            // Triple-buffered FLIP_DISCARD without ALLOW_TEARING lets DWM latch
            // each presented frame cleanly on the exact next VBlank (zero
            // tearing and zero 1:3 VBlank cadence judder on 120 Hz displays)
            // while `Present(0, 0)` returns immediately without blocking GUI input.
            let allow_tearing = false;
            let flags = DXGI_SWAP_CHAIN_FLAG(0);
            let make_swap = |swap_flags: DXGI_SWAP_CHAIN_FLAG| {
                factory.CreateSwapChainForHwnd(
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
                        BufferCount: 3,
                        Scaling: DXGI_SCALING_STRETCH,
                        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                        Flags: swap_flags.0 as u32,
                        ..Default::default()
                    },
                    None,
                    None,
                )
            };
            let (swap, used_flags, used_tearing) = match make_swap(flags) {
                Ok(swap) => (swap, flags, allow_tearing),
                Err(_) => (
                    make_swap(DXGI_SWAP_CHAIN_FLAG(0))?,
                    DXGI_SWAP_CHAIN_FLAG(0),
                    false,
                ),
            };
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            (swap, used_flags, used_tearing)
        };
        Ok(Self {
            device,
            swap,
            composition: None,
            flags,
            allow_tearing,
            size,
        })
    }

    /// Presents premultiplied BGRA8 frames with per-pixel alpha transparency
    /// directly through DirectComposition onto a `WS_EX_NOREDIRECTIONBITMAP`
    /// transient popup HWND so layered menus keep their own rounded corners and
    /// smooth drop shadows without a solid black bounding box.
    fn new_composition(device: Arc<Device>, hwnd: HWND, size: [u32; 2]) -> Result<Self> {
        let dxgi: IDXGIDevice = device.raw().cast()?;
        // SAFETY: device and live popup HWND outlive the composition target and swapchain.
        let (swap, composition) = unsafe {
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let swap = factory.CreateSwapChainForComposition(
                device.raw(),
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
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    ..Default::default()
                },
                None,
            )?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;
            (
                swap,
                CompositionTarget {
                    device: dcomp,
                    _target: target,
                    _visual: visual,
                },
            )
        };
        Ok(Self {
            device,
            swap,
            composition: Some(composition),
            flags: DXGI_SWAP_CHAIN_FLAG(0),
            allow_tearing: false,
            size,
        })
    }

    fn present(
        &mut self,
        image: &Image,
        crop: Crop,
        converter: &mut Option<ColorConverter>,
    ) -> Result<()> {
        ensure!(
            matches!(image.format(), PixelFormat::Bgra8 | PixelFormat::Nv12)
                && image.device().raw() == self.device.raw(),
            "presenter device/format mismatch"
        );
        // SAFETY: no buffer reference escapes this method; resize occurs before GetBuffer.
        unsafe {
            let resized = self.size != crop.size;
            if resized {
                self.swap.ResizeBuffers(
                    0,
                    crop.size[0],
                    crop.size[1],
                    DXGI_FORMAT_UNKNOWN,
                    self.flags,
                )?;
                self.size = crop.size;
            }
            let buffer: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            match image.format() {
                PixelFormat::Nv12 => {
                    let conv = match converter {
                        Some(existing) => existing,
                        None => converter.insert(ColorConverter::new(self.device.clone())?),
                    };
                    conv.render_nv12_to_bgra(image, crop.origin, &buffer, self.size)?;
                }
                PixelFormat::Bgra8 => {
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
                }
                PixelFormat::R8 => unreachable!("validated format above"),
            }
            let present_flags = if self.allow_tearing && self.composition.is_none() {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            if self.swap.Present(0, present_flags).is_err() && self.allow_tearing {
                self.allow_tearing = false;
                self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
            }
            if resized && let Some(comp) = &self.composition {
                comp.device.Commit()?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_windows_graphics::DevicePolicy;

    #[test]
    fn direct_composition_presenter_handles_premultiplied_alpha_and_resize() {
        let (viewer, configured) = Viewer::for_mapping_with_overlay(
            None,
            Some(99),
            crate::viewer::OverlayKind::TransientPopup,
        )
        .unwrap();
        assert!(!configured);
        assert!(viewer.is_transient_popup());

        let device = Device::new(DevicePolicy::Hardware)
            .or_else(|_| Device::new(DevicePolicy::Warp))
            .unwrap();
        let mut pixels = vec![0u8; 64 * 48 * 4];
        for y in 8..40 {
            for x in 8..56 {
                let idx = (y * 64 + x) * 4;
                pixels[idx..idx + 4].copy_from_slice(&[200, 100, 50, 200]);
            }
        }
        let img1 = device
            .upload(PixelFormat::Bgra8, [64, 48], &pixels, 64 * 4)
            .unwrap();
        let mut slot = None;
        let mut converter = None;
        Presenter::draw(
            &mut slot,
            &mut converter,
            viewer.hwnd(),
            &img1,
            Crop {
                origin: [0, 0],
                size: [64, 48],
            },
            true,
        )
        .unwrap();
        assert!(slot.as_ref().unwrap().composition.is_some());

        let img2 = device
            .upload(
                PixelFormat::Bgra8,
                [80, 60],
                &vec![0u8; 80 * 60 * 4],
                80 * 4,
            )
            .unwrap();
        Presenter::draw(
            &mut slot,
            &mut converter,
            viewer.hwnd(),
            &img2,
            Crop {
                origin: [0, 0],
                size: [80, 60],
            },
            true,
        )
        .unwrap();
        assert_eq!(slot.as_ref().unwrap().size, [80, 60]);
    }

    #[test]
    fn hwnd_presenter_renders_nv12_directly_to_swapchain_with_odd_crop() {
        let (viewer, _) = Viewer::for_mapping(None, Some(100)).unwrap();
        let device = Device::new(DevicePolicy::Hardware)
            .or_else(|_| Device::new(DevicePolicy::Warp))
            .unwrap();
        let mut nv12_bytes = vec![128u8; 64 * 48 * 3 / 2];
        nv12_bytes[..64 * 48].fill(200);
        let nv12 = device
            .upload(PixelFormat::Nv12, [64, 48], &nv12_bytes, 64)
            .unwrap();
        let mut slot = None;
        let mut converter = None;
        Presenter::draw(
            &mut slot,
            &mut converter,
            viewer.surface_hwnd(),
            &nv12,
            Crop {
                origin: [3, 5],
                size: [57, 39],
            },
            false,
        )
        .unwrap();
        assert!(converter.is_some());
        assert_eq!(slot.as_ref().unwrap().size, [57, 39]);
    }

    #[test]
    fn frameless_floating_overlay_uses_direct_composition_alpha_while_framed_does_not() {
        let (frameless, _) = Viewer::for_mapping_with_overlay(
            None,
            Some(101),
            crate::viewer::OverlayKind::FloatingOverlay {
                frameless: true,
                no_activate: true,
            },
        )
        .unwrap();
        assert!(frameless.is_floating_overlay());
        assert!(frameless.is_alpha_composed());

        let (framed, _) = Viewer::for_mapping_with_overlay(
            None,
            Some(102),
            crate::viewer::OverlayKind::FloatingOverlay {
                frameless: false,
                no_activate: false,
            },
        )
        .unwrap();
        assert!(framed.is_floating_overlay());
        assert!(!framed.is_alpha_composed());

        let device = Device::new(DevicePolicy::Hardware)
            .or_else(|_| Device::new(DevicePolicy::Warp))
            .unwrap();
        let bgra = device
            .upload(
                PixelFormat::Bgra8,
                [64, 48],
                &vec![0u8; 64 * 48 * 4],
                64 * 4,
            )
            .unwrap();
        let mut slot = None;
        let mut converter = None;
        Presenter::draw(
            &mut slot,
            &mut converter,
            frameless.hwnd(),
            &bgra,
            Crop {
                origin: [0, 0],
                size: [64, 48],
            },
            frameless.is_alpha_composed(),
        )
        .unwrap();
        assert!(slot.as_ref().unwrap().composition.is_some());
    }
}
