//! Visible, non-activating diagnostic for composition swap-chain statistics.
use anyhow::{Result, ensure};
use anyremote_probe::presentation_feedback::{Feedback, Observer, Submission};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
        UI::WindowsAndMessaging::*,
    },
    core::{Interface, w},
};

fn main() -> Result<()> {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            w!("STATIC"),
            w!("AnyRemote display timing probe"),
            WS_OVERLAPPEDWINDOW,
            40,
            40,
            360,
            180,
            None,
            None,
            None,
            None,
        )?;
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.unwrap();
        let context = context.unwrap();
        let dxgi: IDXGIDevice = device.cast()?;
        let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
        let swap = factory.CreateSwapChainForComposition(
            &device,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: 320,
                Height: 120,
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
            },
            None,
        )?;
        let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
        let target = composition.CreateTargetForHwnd(hwnd, true)?;
        let visual = composition.CreateVisual()?;
        visual.SetContent(&swap)?;
        target.SetRoot(&visual)?;
        composition.Commit()?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let origin = Instant::now();
        let received = Arc::new(Mutex::new(Vec::new()));
        let results = received.clone();
        let observer = Observer::new(
            swap.clone(),
            origin,
            Arc::new(move |feedback| {
                println!("{feedback:?}");
                results.lock().unwrap().push(feedback);
            }),
        )?;
        let mut final_count = None;
        for n in 0..180 {
            // End on a static source image; its final display must be confirmed
            // without another input event or image arriving from the server.
            if n < 90 || n == 120 {
                if n == 60 {
                    observer.reset();
                    swap.ResizeBuffers(0, 300, 120, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                }
                let buffer: ID3D11Texture2D = swap.GetBuffer(0)?;
                let mut view = None;
                device.CreateRenderTargetView(&buffer, None, Some(&mut view))?;
                context
                    .ClearRenderTargetView(view.as_ref().unwrap(), &[0.1, 0.2, (n % 2) as f32, 1.]);
                let submit_us = origin.elapsed().as_micros() as u64;
                swap.Present(0, DXGI_PRESENT(0)).ok()?;
                observer.submit(Submission {
                    frame_id: if n == 120 { 89 } else { n },
                    source_us: None,
                    submit_us,
                });
            }
            // Probe pacing only; product paints are driven by incoming images.
            let _ = DCompositionWaitForCompositorClock(None, u32::MAX);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if n == 119 {
                final_count = Some(received.lock().unwrap().len());
            }
        }
        let results = received.lock().unwrap();
        let displayed: Vec<_> = results
            .iter()
            .filter_map(|f| match f {
                Feedback::Displayed {
                    submission,
                    display_us,
                    ..
                } => Some((submission.frame_id, *display_us - submission.submit_us)),
                _ => None,
            })
            .collect();
        ensure!(
            displayed.last().is_some_and(|(id, _)| *id == 89),
            "Final static frame was never confirmed"
        );
        ensure!(
            final_count == Some(results.len()),
            "Static repaint generated more feedback"
        );
        ensure!(
            displayed.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "Duplicate or reordered samples"
        );
        println!(
            "VERIFIED: {} displayed frames; final static frame 89; repaint ignored; resize recovered",
            displayed.len()
        );
        drop(results);
        drop(observer);
        DestroyWindow(hwnd)?;
    }
    Ok(())
}
