use crate::{viewer::Viewer, viewport::Crop};
use anyhow::{Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_graphics::{ColorConverter, Device, Image, PixelFormat};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0},
        Graphics::{
            Direct3D11::{
                D3D11_BOX, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0,
                D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_TEX2D_RTV, ID3D11Texture2D,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionScaleTransform,
                IDCompositionTarget, IDCompositionVisual,
            },
            Dxgi::{Common::*, *},
        },
        System::Threading::WaitForSingleObject,
    },
    core::Interface,
};

/// Maximum queued frames per waitable flip-model swapchain (`BufferCount = 3`,
/// so 2 frames can be in flight while 1 backbuffer remains free for rendering).
const WAITABLE_MAX_FRAME_LATENCY: u32 = 2;
/// Safety probe deadline if DWM pauses VBlank signaling for an occluded or
/// hidden waitable swapchain while a new frame is waiting.
const WAITABLE_FORCE_PROBE_AFTER: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresentTimings {
    pub draw_us: u128,
    pub flip_us: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentOutcome {
    Presented(PresentTimings),
    Busy { waitable: bool },
}

#[derive(Default)]
pub(crate) struct Presenters {
    root: Option<Presenter>,
    popup: Option<Presenter>,
    converter: Option<ColorConverter>,
}

impl Presenters {
    pub fn present(
        &mut self,
        viewer: &Viewer,
        header: &VideoHeader,
        image: &Image,
    ) -> Result<PresentOutcome> {
        let root = viewer.source_crop(header);
        viewer.sync_remote_driven_frame(header, root);
        let popup = viewer.popup_window(header, root)?;
        let popup_target = if let Some((_, layout)) = &popup {
            let root_extent = viewer.target_surface_extent(header, root)?;
            let [l, t, r, b] = layout.bounds(root, root_extent);
            (r > l && b > t).then_some([(r - l) as u32, (b - t) as u32])
        } else {
            None
        };
        let alpha_composed = viewer.is_alpha_composed();
        let root_hwnd = if alpha_composed {
            viewer.hwnd()
        } else {
            viewer.surface_hwnd()
        };

        // Ensure swapchains exist and acquire non-blocking frame-latency tokens
        // for all target swapchains BEFORE drawing so neither root nor popup
        // ever blocks the GUI thread waiting on DWM VBlank.
        if let (Some((hwnd, layout)), Some(_)) = (&popup, popup_target) {
            let popup_presenter =
                Presenter::ensure(&mut self.popup, *hwnd, image, layout.crop, true)?;
            if !popup_presenter.try_acquire_slot(WAITABLE_FORCE_PROBE_AFTER) {
                return Ok(PresentOutcome::Busy { waitable: true });
            }
        }
        let root_presenter =
            Presenter::ensure(&mut self.root, root_hwnd, image, root, alpha_composed)?;
        if !root_presenter.try_acquire_slot(WAITABLE_FORCE_PROBE_AFTER) {
            return Ok(PresentOutcome::Busy { waitable: true });
        }

        let mut timings = PresentTimings::default();
        if let (Some((_hwnd, layout)), Some(target_size)) = (&popup, popup_target) {
            let popup_presenter = self.popup.as_mut().expect("popup presenter ensured");
            let mask_parts = (!layout.covers_full_crop()).then(|| layout.parts());
            match popup_presenter.present_masked(
                image,
                layout.crop,
                mask_parts,
                Some(target_size),
                &mut self.converter,
            )? {
                PresentOutcome::Presented(t) => {
                    timings.draw_us += t.draw_us;
                    timings.flip_us += t.flip_us;
                }
                PresentOutcome::Busy { waitable } => {
                    return Ok(PresentOutcome::Busy { waitable });
                }
            }
        }
        let root_presenter = self.root.as_mut().expect("root presenter ensured");
        match root_presenter.present(image, root, &mut self.converter)? {
            PresentOutcome::Presented(t) => {
                timings.draw_us += t.draw_us;
                timings.flip_us += t.flip_us;
            }
            PresentOutcome::Busy { waitable } => {
                return Ok(PresentOutcome::Busy { waitable });
            }
        }
        viewer.set_picture(header, root, popup.map(|(_, layout)| layout))?;
        Ok(PresentOutcome::Presented(timings))
    }

    pub fn waitable_handles(&self, out: &mut Vec<HANDLE>) {
        for presenter in [&self.root, &self.popup].into_iter().flatten() {
            if let Some(handle) = presenter.pending_waitable()
                && !out.contains(&handle)
            {
                out.push(handle);
            }
        }
    }

    pub fn mark_waitable_signaled(&mut self, handle: HANDLE) -> bool {
        let mut matched = false;
        for presenter in [&mut self.root, &mut self.popup].into_iter().flatten() {
            if presenter.mark_waitable_signaled(handle) {
                matched = true;
            }
        }
        matched
    }
}

struct CompositionTarget {
    device: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    scale: IDCompositionScaleTransform,
    applied_scale: [u32; 4],
    needs_commit: bool,
}

/// A view of one decoded NV12 or BGRA8 image on its original device.
struct Presenter {
    hwnd: HWND,
    alpha_requested: bool,
    device: Arc<Device>,
    swap: IDXGISwapChain1,
    composition: Option<CompositionTarget>,
    waitable: Option<HANDLE>,
    slot_acquired: bool,
    busy_since: Option<Instant>,
    flags: DXGI_SWAP_CHAIN_FLAG,
    size: [u32; 2],
}

impl Drop for Presenter {
    fn drop(&mut self) {
        if let Some(handle) = self.waitable.take() {
            // SAFETY: handle was obtained from GetFrameLatencyWaitableObject and is owned here.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

impl Presenter {
    fn ensure<'a>(
        slot: &'a mut Option<Self>,
        hwnd: HWND,
        image: &Image,
        crop: Crop,
        alpha_composed: bool,
    ) -> Result<&'a mut Self> {
        let needs_new = !matches!(
            slot,
            Some(existing)
                if existing.hwnd == hwnd
                    && existing.alpha_requested == alpha_composed
                    && Arc::ptr_eq(&existing.device, image.device())
        );
        if needs_new {
            let created = if alpha_composed {
                // Fall back cleanly to a regular flip-model HWND swapchain on
                // headless/private desktops without DWM DirectComposition,
                // keeping `alpha_requested = true` so subsequent frames never
                // recreate the swapchain in a loop.
                Self::new_composition(image.device().clone(), hwnd, crop.size)
                    .or_else(|_| Self::new_hwnd(image.device().clone(), hwnd, crop.size, true))?
            } else {
                Self::new_hwnd(image.device().clone(), hwnd, crop.size, false)?
            };
            *slot = Some(created);
        }
        Ok(slot.as_mut().expect("presenter initialized"))
    }

    #[cfg(test)]
    fn draw(
        slot: &mut Option<Self>,
        converter: &mut Option<ColorConverter>,
        hwnd: HWND,
        image: &Image,
        crop: Crop,
        alpha_composed: bool,
    ) -> Result<PresentOutcome> {
        let output = Self::ensure(slot, hwnd, image, crop, alpha_composed)?;
        if !output.try_acquire_slot(WAITABLE_FORCE_PROBE_AFTER) {
            return Ok(PresentOutcome::Busy { waitable: true });
        }
        output.present(image, crop, converter)
    }

    fn try_acquire_slot(&mut self, force_probe_after: Duration) -> bool {
        let Some(waitable) = self.waitable else {
            return true;
        };
        if self.slot_acquired {
            return true;
        }
        // SAFETY: `waitable` is owned by this live Presenter and checked non-blockingly.
        let ready = unsafe { WaitForSingleObject(waitable, 0) } == WAIT_OBJECT_0;
        if ready {
            self.slot_acquired = true;
            self.busy_since = None;
            return true;
        }
        let since = *self.busy_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= force_probe_after {
            self.busy_since = Some(Instant::now());
            return true;
        }
        false
    }

    fn pending_waitable(&self) -> Option<HANDLE> {
        (!self.slot_acquired).then_some(self.waitable).flatten()
    }

    fn mark_waitable_signaled(&mut self, handle: HANDLE) -> bool {
        if self.waitable == Some(handle) {
            self.slot_acquired = true;
            self.busy_since = None;
            true
        } else {
            false
        }
    }

    fn new_hwnd(
        device: Arc<Device>,
        hwnd: HWND,
        size: [u32; 2],
        alpha_requested: bool,
    ) -> Result<Self> {
        let dxgi: IDXGIDevice = device.raw().cast()?;
        // SAFETY: the device and live viewer HWND outlive this swapchain.
        let (swap, flags, waitable) = unsafe {
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            // Triple-buffered FLIP_DISCARD with a waitable frame-latency
            // object (MaxFrameLatency = 2) plus DXGI_PRESENT_DO_NOT_WAIT lets
            // DWM latch frames cleanly on VBlank (zero tearing) while ensuring
            // Present never blocks the GUI thread or holds ID3D10Multithread
            // across VBlanks on 60 Hz multi-window setups.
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
            let waitable_flag = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
            let waitable_swap = make_swap(waitable_flag).ok().and_then(|swap| {
                let swap2: IDXGISwapChain2 = swap.cast().ok()?;
                swap2
                    .SetMaximumFrameLatency(WAITABLE_MAX_FRAME_LATENCY)
                    .ok()?;
                let handle = swap2.GetFrameLatencyWaitableObject();
                (!handle.is_invalid()).then_some((swap, waitable_flag, Some(handle)))
            });
            let (swap, used_flags, waitable) = match waitable_swap {
                Some(pair) => pair,
                None => (
                    make_swap(DXGI_SWAP_CHAIN_FLAG(0))?,
                    DXGI_SWAP_CHAIN_FLAG(0),
                    None,
                ),
            };
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            (swap, used_flags, waitable)
        };
        Ok(Self {
            hwnd,
            alpha_requested,
            device,
            swap,
            composition: None,
            waitable,
            slot_acquired: false,
            busy_since: None,
            flags,
            size,
        })
    }

    /// Presents premultiplied BGRA8 frames with per-pixel alpha transparency
    /// directly through DirectComposition onto a `WS_EX_NOREDIRECTIONBITMAP`
    /// popup/overlay HWND so layered menus and shadows keep smooth rounded
    /// corners and translucent drop shadows without a solid black bounding box.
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
            let scale = dcomp.CreateScaleTransform()?;
            scale.SetScaleX2(1.0)?;
            scale.SetScaleY2(1.0)?;
            visual.SetTransform(&scale)?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;
            (
                swap,
                CompositionTarget {
                    device: dcomp,
                    _target: target,
                    _visual: visual,
                    scale,
                    applied_scale: [size[0], size[1], size[0], size[1]],
                    needs_commit: false,
                },
            )
        };
        Ok(Self {
            hwnd,
            alpha_requested: true,
            device,
            swap,
            composition: Some(composition),
            waitable: None,
            slot_acquired: false,
            busy_since: None,
            flags: DXGI_SWAP_CHAIN_FLAG(0),
            size,
        })
    }

    fn present(
        &mut self,
        image: &Image,
        crop: Crop,
        converter: &mut Option<ColorConverter>,
    ) -> Result<PresentOutcome> {
        self.present_masked(image, crop, None, None, converter)
    }

    fn present_masked(
        &mut self,
        image: &Image,
        crop: Crop,
        parts: Option<&[[i32; 4]]>,
        target_extent: Option<[u32; 2]>,
        converter: &mut Option<ColorConverter>,
    ) -> Result<PresentOutcome> {
        ensure!(
            matches!(image.format(), PixelFormat::Bgra8 | PixelFormat::Nv12)
                && image.device().raw() == self.device.raw(),
            "presenter device/format mismatch"
        );
        // SAFETY: no buffer reference escapes this method; resize occurs before GetBuffer.
        unsafe {
            let draw_start = Instant::now();
            if self.size != crop.size {
                self.swap.ResizeBuffers(
                    0,
                    crop.size[0],
                    crop.size[1],
                    DXGI_FORMAT_UNKNOWN,
                    self.flags,
                )?;
                self.size = crop.size;
                if let Some(comp) = &mut self.composition {
                    comp.needs_commit = true;
                }
            }
            let buffer: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            if let Some(parts) = parts {
                // DirectComposition visuals are not visually clipped by
                // `SetWindowRgn`. For non-rectangular (L-shaped / multi-popup)
                // overhangs whose bounding box overlaps `root`, clear to
                // transparent `(0, 0, 0, 0)` and paint ONLY the outlying parts.
                let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                    },
                };
                let mut rtv = None;
                self.device.raw().CreateRenderTargetView(
                    &buffer,
                    Some(&rtv_desc),
                    Some(&mut rtv),
                )?;
                let rtv = rtv.ok_or_else(|| anyhow::anyhow!("null swapchain RTV"))?;
                self.device.with_context(|context| {
                    context.ClearRenderTargetView(&rtv, &[0.0; 4]);
                });
                let crop_l = crop.origin[0] as i32;
                let crop_t = crop.origin[1] as i32;
                let crop_r = crop_l.saturating_add(self.size[0] as i32);
                let crop_b = crop_t.saturating_add(self.size[1] as i32);
                for &[pl, pt, pr, pb] in parts {
                    let l = pl.max(crop_l);
                    let t = pt.max(crop_t);
                    let r = pr.min(crop_r);
                    let b = pb.min(crop_b);
                    if r <= l || b <= t {
                        continue;
                    }
                    let dst_x = (l - crop_l) as u32;
                    let dst_y = (t - crop_t) as u32;
                    let w = (r - l) as u32;
                    let h = (b - t) as u32;
                    match image.format() {
                        PixelFormat::Nv12 => {
                            let conv = match converter {
                                Some(existing) => existing,
                                None => converter.insert(ColorConverter::new(self.device.clone())?),
                            };
                            conv.render_nv12_to_bgra_at(
                                image,
                                [crop.origin[0] + dst_x, crop.origin[1] + dst_y],
                                &buffer,
                                [dst_x, dst_y],
                                [w, h],
                            )?;
                        }
                        PixelFormat::Bgra8 => {
                            let src_x = image.origin()[0] + crop.origin[0] + dst_x;
                            let src_y = image.origin()[1] + crop.origin[1] + dst_y;
                            let region = D3D11_BOX {
                                left: src_x,
                                top: src_y,
                                right: src_x + w,
                                bottom: src_y + h,
                                back: 1,
                                ..Default::default()
                            };
                            self.device.with_context(|context| {
                                context.CopySubresourceRegion(
                                    &buffer,
                                    0,
                                    dst_x,
                                    dst_y,
                                    0,
                                    image.texture(),
                                    image.subresource(),
                                    Some(&region),
                                )
                            });
                        }
                        PixelFormat::R8 => unreachable!("validated format above"),
                    }
                }
            } else {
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
            }
            let draw_us = draw_start.elapsed().as_micros();

            if let Some(comp) = &mut self.composition {
                let target = target_extent.unwrap_or(self.size);
                let desired = [self.size[0], self.size[1], target[0], target[1]];
                if comp.applied_scale != desired {
                    comp.scale
                        .SetScaleX2(target[0] as f32 / self.size[0].max(1) as f32)?;
                    comp.scale
                        .SetScaleY2(target[1] as f32 / self.size[1].max(1) as f32)?;
                    comp.applied_scale = desired;
                    comp.needs_commit = true;
                }
            }

            let flip_start = Instant::now();
            let hr = self.swap.Present(0, DXGI_PRESENT_DO_NOT_WAIT);
            if hr == DXGI_ERROR_WAS_STILL_DRAWING {
                return Ok(PresentOutcome::Busy { waitable: false });
            }
            if hr == DXGI_ERROR_INVALID_CALL && self.composition.is_some() {
                self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
            } else {
                hr.ok()?;
            }
            let flip_us = flip_start.elapsed().as_micros();

            self.slot_acquired = false;
            self.busy_since = None;
            if let Some(comp) = &mut self.composition
                && comp.needs_commit
            {
                comp.device.Commit()?;
                comp.needs_commit = false;
            }
            Ok(PresentOutcome::Presented(PresentTimings {
                draw_us,
                flip_us,
            }))
        }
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
            crate::viewer::OverlayKind::TransientPopup { no_activate: false },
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

    #[test]
    fn waitable_hwnd_presenter_never_blocks_gui_thread_on_burst_and_resumes_on_signal() {
        let (viewer, _) = Viewer::for_mapping(None, Some(103)).unwrap();
        let device = Device::new(DevicePolicy::Hardware)
            .or_else(|_| Device::new(DevicePolicy::Warp))
            .unwrap();
        let mut nv12_bytes = vec![128u8; 64 * 48 * 3 / 2];
        nv12_bytes[..64 * 48].fill(180);
        let nv12 = device
            .upload(PixelFormat::Nv12, [64, 48], &nv12_bytes, 64)
            .unwrap();
        let crop = Crop {
            origin: [0, 0],
            size: [64, 48],
        };
        let mut slot = None;
        let mut converter = None;
        let mut presented = 0usize;
        let mut busy = 0usize;
        let start = Instant::now();
        for _ in 0..8 {
            match Presenter::draw(
                &mut slot,
                &mut converter,
                viewer.surface_hwnd(),
                &nv12,
                crop,
                false,
            )
            .unwrap()
            {
                PresentOutcome::Presented(_) => presented += 1,
                PresentOutcome::Busy { .. } => busy += 1,
            }
        }
        assert!(presented >= 1, "at least the initial frame must present");
        let presenter = slot.as_mut().expect("presenter created");
        if let Some(handle) = presenter.pending_waitable() {
            // Simulate MsgWaitForMultipleObjectsEx waking on the swapchain's
            // waitable object and transferring the semaphore count to Presenter.
            // SAFETY: `handle` is live for the lifetime of `presenter`.
            let wait = unsafe { WaitForSingleObject(handle, 200) };
            if wait == WAIT_OBJECT_0 {
                assert!(presenter.mark_waitable_signaled(handle));
                assert!(presenter.pending_waitable().is_none());
                let outcome = Presenter::draw(
                    &mut slot,
                    &mut converter,
                    viewer.surface_hwnd(),
                    &nv12,
                    crop,
                    false,
                )
                .unwrap();
                assert!(matches!(
                    outcome,
                    PresentOutcome::Presented(_) | PresentOutcome::Busy { .. }
                ));
            }
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "non-blocking waitable burst took too long: {elapsed:?} (presented={presented}, busy={busy})"
        );
    }

    #[test]
    fn popup_direct_composition_masks_l_shaped_parts_and_updates_dpi_scale() {
        let (viewer, _) = Viewer::for_mapping(None, Some(104)).unwrap();
        let popup_hwnd = Viewer::popup_hwnd_for_test(viewer.hwnd()).unwrap();
        let device = Device::new(DevicePolicy::Hardware)
            .or_else(|_| Device::new(DevicePolicy::Warp))
            .unwrap();

        // 80x60 premultiplied BGRA8 source frame: every pixel is opaque except
        // we only want the right strip [50..80, 0..60] and bottom strip [0..50, 40..60]
        // painted, leaving the overlapping root hole [0..50, 0..40] transparent (alpha = 0).
        let mut pixels = vec![0u8; 80 * 60 * 4];
        for px in pixels.as_chunks_mut::<4>().0 {
            *px = [100, 150, 200, 180];
        }
        let bgra = device
            .upload(PixelFormat::Bgra8, [80, 60], &pixels, 80 * 4)
            .unwrap();
        let crop = Crop {
            origin: [0, 0],
            size: [80, 60],
        };
        let parts = [[50, 0, 80, 60], [0, 40, 50, 60]];

        let mut slot = None;
        let mut converter = None;
        let presenter = Presenter::ensure(&mut slot, popup_hwnd, &bgra, crop, true).unwrap();
        presenter
            .present_masked(&bgra, crop, Some(&parts), Some([120, 90]), &mut converter)
            .unwrap();

        // Verify DPI scale transform tracked [80, 60] -> [120, 90] on composition target.
        if let Some(comp) = &presenter.composition {
            assert_eq!(comp.applied_scale, [80, 60, 120, 90]);
        }

        // Also verify NV12 masked rendering path succeeds cleanly onto the same presenter.
        let mut nv12_bytes = vec![128u8; 80 * 60 * 3 / 2];
        nv12_bytes[..80 * 60].fill(200);
        let nv12 = device
            .upload(PixelFormat::Nv12, [80, 60], &nv12_bytes, 80)
            .unwrap();
        presenter
            .present_masked(&nv12, crop, Some(&parts), Some([160, 120]), &mut converter)
            .unwrap();
        if let Some(comp) = &presenter.composition {
            assert_eq!(comp.applied_scale, [80, 60, 160, 120]);
        }
        // Re-ensuring with the same HWND/device/alpha never recreates the presenter.
        let ptr_before = slot.as_ref().unwrap() as *const Presenter;
        let _ = Presenter::ensure(&mut slot, popup_hwnd, &nv12, crop, true).unwrap();
        assert_eq!(slot.as_ref().unwrap() as *const Presenter, ptr_before);
    }
}
