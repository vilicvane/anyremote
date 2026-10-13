//! Synthetic GPU checks; never capture or create a user window.
#![cfg(windows)]

use anyremote_windows_graphics::{
    ColorConverter, Device, DeviceKind, DevicePolicy, ErrorKind, Image, PixelFormat,
};
use windows::Win32::Graphics::Direct3D11::*;

fn warp() -> std::sync::Arc<Device> {
    Device::new(DevicePolicy::Warp).unwrap()
}

#[test]
fn uploads_crop_stride_and_owned_copy_preserve_pixels() {
    let device = warp();
    assert_eq!(device.kind(), DeviceKind::Warp);
    let pixels = [
        1, 2, 3, 255, 4, 5, 6, 128, 99, 99, 99, 99, 7, 8, 9, 64, 10, 11, 12, 0,
    ];
    let image = device
        .upload(PixelFormat::Bgra8, [2, 2], &pixels, 12)
        .unwrap();
    assert_eq!(
        image.readback().unwrap(),
        [1, 2, 3, 255, 4, 5, 6, 128, 7, 8, 9, 64, 10, 11, 12, 0]
    );
    let crop = image.crop([1, 0], [1, 2]).unwrap();
    let copy = crop.copy_owned().unwrap();
    assert_eq!(crop.origin(), [1, 0]);
    assert_eq!(copy.origin(), [0, 0]);
    assert_eq!(copy.readback().unwrap(), [4, 5, 6, 128, 10, 11, 12, 0]);
    let external_copy = Image::copy_from(device.clone(), image.texture(), 0, image.size()).unwrap();
    let replacement = [55_u8; 16];
    device.with_context(|c| {
        // SAFETY: the source has exactly 2x2 BGRA storage; no reader runs concurrently.
        unsafe { c.UpdateSubresource(image.texture(), 0, None, replacement.as_ptr().cast(), 8, 0) };
    });
    assert_eq!(image.readback().unwrap(), replacement);
    assert_eq!(external_copy.readback().unwrap()[0], 1);
    drop(image);
    drop(device);
    assert_eq!(copy.readback().unwrap(), [4, 5, 6, 128, 10, 11, 12, 0]);
}

#[test]
fn native_array_slice_copy_does_not_borrow_or_pick_slice_zero() {
    let device = warp();
    let first = [1_u8; 16];
    let second = [2_u8; 16];
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 2,
        Height: 2,
        MipLevels: 1,
        ArraySize: 2,
        Format: PixelFormat::Bgra8.dxgi(),
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let initial = [
        D3D11_SUBRESOURCE_DATA {
            pSysMem: first.as_ptr().cast(),
            SysMemPitch: 8,
            SysMemSlicePitch: 0,
        },
        D3D11_SUBRESOURCE_DATA {
            pSysMem: second.as_ptr().cast(),
            SysMemPitch: 8,
            SysMemSlicePitch: 0,
        },
    ];
    let mut texture = None;
    // SAFETY: two array slices have two complete initial-data descriptors and live buffers.
    unsafe {
        device
            .raw()
            .CreateTexture2D(&desc, Some(initial.as_ptr()), Some(&mut texture))
    }
    .unwrap();
    let texture = texture.unwrap();
    let copied = Image::copy_from(device, &texture, 1, [2, 2]).unwrap();
    drop(texture);
    assert_eq!(copied.subresource(), 0);
    assert_eq!(copied.readback().unwrap(), second);
}

#[test]
fn rejects_bad_layout_crop_and_cross_device_input() {
    let device = warp();
    let other = warp();
    assert_eq!(
        device
            .upload(PixelFormat::Bgra8, [2, 2], &[0; 16], 7)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidArgument
    );
    assert!(
        device
            .upload(PixelFormat::Bgra8, [2, 2], &[0; 15], 8)
            .is_err()
    );
    assert!(device.upload(PixelFormat::R8, [0, 1], &[], 0).is_err());
    assert!(
        device
            .upload(PixelFormat::Nv12, [3, 2], &[0; 12], 3)
            .is_err()
    );
    let image = device
        .upload(PixelFormat::Bgra8, [2, 2], &[0; 16], 8)
        .unwrap();
    assert!(image.crop([u32::MAX, 0], [1, 1]).is_err());
    assert!(image.crop([1, 1], [2, 1]).is_err());
    assert_eq!(
        Image::copy_from(other.clone(), image.texture(), 0, [2, 2])
            .err()
            .unwrap()
            .kind(),
        ErrorKind::DeviceMismatch
    );
    let converter = ColorConverter::new(other).unwrap();
    assert_eq!(
        converter.to_nv12(&image, [2, 2]).err().unwrap().kind(),
        ErrorKind::DeviceMismatch
    );
}

#[test]
fn nv12_upload_readback_crop_and_independent_copy() {
    let device = warp();
    let bytes = [
        16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 235, 16, 12, 34, 56, 78,
        90, 123, 145, 167,
    ];
    let image = device.upload(PixelFormat::Nv12, [4, 4], &bytes, 4).unwrap();
    assert_eq!(image.readback().unwrap(), bytes);
    let crop = image.crop([2, 2], [2, 2]).unwrap();
    assert_eq!(crop.readback().unwrap(), [176, 192, 235, 16, 145, 167]);
    assert_eq!(
        crop.copy_owned().unwrap().readback().unwrap(),
        [176, 192, 235, 16, 145, 167]
    );
    let copied = Image::copy_from(device, image.texture(), 0, [4, 4]).unwrap();
    drop(image);
    assert_eq!(copied.readback().unwrap(), bytes);
    assert!(copied.crop([1, 0], [2, 2]).is_err());
}

fn assert_near(actual: u8, expected: u8, tolerance: u8) {
    assert!(
        actual.abs_diff(expected) <= tolerance,
        "{actual} differs from {expected} by more than {tolerance}"
    );
}

#[test]
fn bt709_limited_and_chroma_blocks_have_explicit_sampling() {
    let device = warp();
    let converter = ColorConverter::new(device.clone()).unwrap();
    let row = [
        0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0, 255,
    ];
    let bgra = [row, row].concat();
    let input = device
        .upload(PixelFormat::Bgra8, [4, 2], &bgra, 16)
        .unwrap();
    let nv12 = converter.to_nv12(&input, [4, 2]).unwrap();
    let bytes = nv12.readback().unwrap();
    for x in [0, 1, 4, 5] {
        assert_near(bytes[x], 63, 1);
    }
    for x in [2, 3, 6, 7] {
        assert_near(bytes[x], 32, 1);
    }
    for (actual, expected) in bytes[8..].iter().zip([102, 240, 240, 118]) {
        assert_near(*actual, expected, 1);
    }
    let restored = converter.to_bgra(&nv12).unwrap();
    for (actual, expected) in restored.readback().unwrap().iter().zip(&bgra) {
        assert_near(*actual, *expected, 3);
    }
    // Adjacent chroma blocks remain distinct even at their shared text-like edge.
    let adjacent = [126, 126, 126, 126, 126, 126, 126, 126, 128, 128, 240, 128];
    let image = device
        .upload(PixelFormat::Nv12, [4, 2], &adjacent, 4)
        .unwrap();
    let decoded = converter.to_bgra(&image).unwrap().readback().unwrap();
    assert_eq!(&decoded[0..4], &decoded[4..8]);
    assert_eq!(&decoded[8..12], &decoded[12..16]);
    assert!(decoded[8] > decoded[4] + 60);
}

#[test]
fn odd_visible_bounds_pad_by_repeating_edges() {
    let device = warp();
    let converter = ColorConverter::new(device.clone()).unwrap();
    let image = device
        .upload(PixelFormat::Bgra8, [1, 1], &[0, 255, 0, 255], 4)
        .unwrap();
    let nv12 = converter.to_nv12(&image, [4, 4]).unwrap();
    let bytes = nv12.readback().unwrap();
    assert!(bytes[..16].iter().all(|v| *v == bytes[0]));
    for uv in bytes[16..].as_chunks::<2>().0 {
        assert_eq!(uv, &bytes[16..18]);
    }
    assert!(converter.to_nv12(&image, [3, 2]).is_err());
    let large = device
        .upload(PixelFormat::Bgra8, [3, 3], &[0; 36], 12)
        .unwrap();
    assert!(converter.to_nv12(&large, [2, 2]).is_err());
}

#[test]
fn alpha_is_exact_and_opacity_checks_every_crop_pixel() {
    let device = warp();
    let converter = ColorConverter::new(device.clone()).unwrap();
    let pixels = [100, 50, 200, 255, 200, 100, 50, 128, 255, 128, 64, 0];
    let straight = device
        .upload(PixelFormat::Bgra8, [3, 1], &pixels, 12)
        .unwrap();
    let alpha = converter.extract_alpha(&straight).unwrap();
    assert_eq!(alpha.readback().unwrap(), [255, 128, 0]);
    let premultiplied = converter.premultiply(&straight).unwrap();
    assert_eq!(
        premultiplied.readback().unwrap(),
        [100, 50, 200, 255, 100, 50, 25, 128, 0, 0, 0, 0]
    );
    assert_eq!(
        converter
            .restore_alpha(&straight, &alpha)
            .unwrap()
            .readback()
            .unwrap(),
        premultiplied.readback().unwrap()
    );
    let recovered = converter
        .unpremultiply(&premultiplied)
        .unwrap()
        .readback()
        .unwrap();
    for (a, b) in recovered[..8].iter().zip(&pixels[..8]) {
        assert_near(*a, *b, 1);
    }
    assert_eq!(&recovered[8..], &[0, 0, 0, 0]);
    assert!(
        converter
            .is_opaque(&straight.crop([0, 0], [1, 1]).unwrap())
            .unwrap()
    );
    assert!(!converter.is_opaque(&straight).unwrap());
    assert!(!converter.is_opaque(&alpha).unwrap());
    let size = [259, 257];
    let mut alpha_bytes = vec![255; size[0] as usize * size[1] as usize];
    let opaque = device
        .upload(PixelFormat::R8, size, &alpha_bytes, size[0])
        .unwrap();
    assert!(converter.is_opaque(&opaque).unwrap());
    *alpha_bytes.last_mut().unwrap() = 254;
    let almost = device
        .upload(PixelFormat::R8, size, &alpha_bytes, size[0])
        .unwrap();
    assert!(!converter.is_opaque(&almost).unwrap());
    assert!(
        converter
            .is_opaque(&almost.crop([0, 0], [258, 256]).unwrap())
            .unwrap()
    );
}

#[test]
fn shared_context_supports_independent_threads() {
    fn require_send_sync<T: Send + Sync>() {}
    require_send_sync::<Device>();
    require_send_sync::<Image>();
    require_send_sync::<ColorConverter>();
    let device = warp();
    let threads: Vec<_> = (0..4)
        .map(|value| {
            let device = device.clone();
            std::thread::spawn(move || {
                let image = device
                    .upload(PixelFormat::R8, [17, 19], &[value; 323], 17)
                    .unwrap();
                for _ in 0..4 {
                    assert_eq!(
                        image.copy_owned().unwrap().readback().unwrap(),
                        [value; 323]
                    );
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn independently_cropped_color_and_alpha_keep_their_own_origins() {
    let device = warp();
    let converter = ColorConverter::new(device.clone()).unwrap();
    let colors = [
        0, 0, 0, 255, 80, 120, 200, 255, 200, 40, 100, 255, 0, 0, 0, 255,
    ];
    let color = device
        .upload(PixelFormat::Bgra8, [4, 1], &colors, 16)
        .unwrap();
    let alpha = device
        .upload(PixelFormat::R8, [5, 1], &[1, 2, 128, 64, 5], 5)
        .unwrap();
    let restored = converter
        .restore_alpha(
            &color.crop([1, 0], [2, 1]).unwrap(),
            &alpha.crop([2, 0], [2, 1]).unwrap(),
        )
        .unwrap();
    assert_eq!(
        restored.readback().unwrap(),
        [40, 60, 100, 128, 50, 10, 25, 64]
    );
    assert!(converter.restore_alpha(&color, &alpha).is_err());

    let color_grid = [
        0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255,
        255, 255, 0, 0, 255, 255, 0, 0, 255,
    ];
    let color = device
        .upload(PixelFormat::Bgra8, [4, 2], &color_grid, 16)
        .unwrap();
    let blue_crop = color.crop([2, 0], [2, 2]).unwrap();
    let from_crop = converter.to_nv12(&blue_crop, [2, 2]).unwrap();
    let whole = converter.to_nv12(&color, [4, 2]).unwrap();
    let nv12_crop = whole.crop([2, 0], [2, 2]).unwrap();
    assert_eq!(from_crop.readback().unwrap(), nv12_crop.readback().unwrap());
    assert_eq!(
        converter.to_bgra(&from_crop).unwrap().readback().unwrap(),
        converter.to_bgra(&nv12_crop).unwrap().readback().unwrap()
    );
}

#[test]
fn every_alpha_value_survives_gpu_extraction_and_restore() {
    let device = warp();
    let converter = ColorConverter::new(device.clone()).unwrap();
    let bytes: Vec<u8> = (0..=255).flat_map(|alpha| [255, 255, 255, alpha]).collect();
    let straight = device
        .upload(PixelFormat::Bgra8, [256, 1], &bytes, 1024)
        .unwrap();
    let alpha = converter.extract_alpha(&straight).unwrap();
    assert_eq!(alpha.readback().unwrap(), (0..=255).collect::<Vec<u8>>());
    let restored = converter.restore_alpha(&straight, &alpha).unwrap();
    let expected: Vec<u8> = (0..=255).flat_map(|alpha| [alpha; 4]).collect();
    assert_eq!(restored.readback().unwrap(), expected);
}

#[test]
fn conversion_establishes_pipeline_state_and_leaves_no_bound_targets() {
    let device = warp();
    let converter = ColorConverter::new(device.clone()).unwrap();
    let mut blend = None;
    let mut rasterizer = None;
    let blend_desc = D3D11_BLEND_DESC {
        RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
            RenderTargetWriteMask: 0,
            ..Default::default()
        }; 8],
        ..Default::default()
    };
    // SAFETY: owned output slots and initialized state descriptors with valid D3D enum values.
    unsafe {
        device
            .raw()
            .CreateBlendState(&blend_desc, Some(&mut blend))
            .unwrap();
        device
            .raw()
            .CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_WIREFRAME,
                    CullMode: D3D11_CULL_FRONT,
                    ScissorEnable: true.into(),
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut rasterizer),
            )
            .unwrap();
    }
    device.with_context(|c| {
        // SAFETY: live state resources, no aliased mapped memory; this simulates a preceding native renderer.
        unsafe {
            c.OMSetBlendState(blend.as_ref(), None, 0);
            c.RSSetState(rasterizer.as_ref());
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: 1.0,
                Height: 1.0,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.RSSetScissorRects(Some(&[windows::Win32::Foundation::RECT::default()]));
        }
    });
    let input = device
        .upload(PixelFormat::Bgra8, [2, 2], &[10, 20, 30, 128].repeat(4), 8)
        .unwrap();
    assert_eq!(
        converter.extract_alpha(&input).unwrap().readback().unwrap(),
        [128; 4]
    );
    device.with_context(|c| {
        let mut targets = [None];
        let mut sources = [None];
        // SAFETY: initialized one-element output slices receive owned COM references.
        unsafe {
            c.OMGetRenderTargets(Some(&mut targets), None);
            c.PSGetShaderResources(0, Some(&mut sources));
        }
        assert!(targets[0].is_none());
        assert!(sources[0].is_none());
    });
}

#[test]
fn one_converter_serializes_constants_for_concurrent_operations() {
    let device = warp();
    let converter = std::sync::Arc::new(ColorConverter::new(device.clone()).unwrap());
    let threads: Vec<_> = (1..=4)
        .map(|value| {
            let device = device.clone();
            let converter = converter.clone();
            std::thread::spawn(move || {
                let size = [value as u32 * 7, value as u32 * 9];
                let bytes = [80, 120, 200, value * 50].repeat(size[0] as usize * size[1] as usize);
                let input = device
                    .upload(PixelFormat::Bgra8, size, &bytes, size[0] * 4)
                    .unwrap();
                for _ in 0..6 {
                    let alpha = converter.extract_alpha(&input).unwrap();
                    assert_eq!(
                        alpha.readback().unwrap(),
                        vec![value * 50; size[0] as usize * size[1] as usize]
                    );
                    assert!(!converter.is_opaque(&input).unwrap());
                    let coded_size = size.map(|n| n.div_ceil(2) * 2);
                    let nv12 = converter.to_nv12(&input, coded_size).unwrap();
                    let back = converter.to_bgra(&nv12).unwrap();
                    assert_eq!(back.size(), coded_size);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}
