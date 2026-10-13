//! Explicit native teardown experiments. This is not a replacement capture backend.
//! All variants share construction, first-frame release, and event revocation.
//! Only the named close order differs; no private Windows interface is called.

use super::{CloseOrder, Trace};
use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::Device;
use serde_json::json;
use std::{
    marker::PhantomData,
    ptr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
            GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::HWND,
        Graphics::Dxgi::IDXGIDevice,
        System::WinRT::{
            Direct3D11::CreateDirect3D11DeviceFromDXGIDevice,
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
    core::{IInspectable, Interface},
};

pub(super) struct NativeCapture {
    session: Option<GraphicsCaptureSession>,
    pool: Option<Direct3D11CaptureFramePool>,
    item: Option<GraphicsCaptureItem>,
    frame_token: Option<i64>,
    closed_token: Option<i64>,
    closed: Arc<AtomicBool>,
    trace: Trace,
    _winrt_device: IDirect3DDevice,
    _device: Arc<Device>,
    // The outer probe initializes the MTA before construction and outlives Drop.
    _thread_bound: PhantomData<Rc<()>>,
}

impl NativeCapture {
    pub(super) fn start(
        device: Arc<Device>,
        trace: Trace,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        ensure!(
            GraphicsCaptureSession::IsSupported()?,
            "Windows Graphics Capture is unavailable"
        );
        let dxgi: IDXGIDevice = device.raw().cast()?;
        // SAFETY: the D3D device remains owned through all capture and pool teardown.
        let winrt_device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: this is the window created by the probe's own source UI thread.
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(HWND(trace.window as *mut _))? };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            item.Size()?,
        )?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(session) => session,
            Err(error) => {
                let _ = pool.Close();
                return Err(error.into());
            }
        };
        let mut capture = Self {
            session: Some(session),
            pool: Some(pool),
            item: Some(item),
            frame_token: None,
            closed_token: None,
            closed: Arc::new(AtomicBool::new(false)),
            trace,
            _winrt_device: winrt_device,
            _device: device,
            _thread_bound: PhantomData,
        };
        let closed = capture.closed.clone();
        let closed_wake = wake.clone();
        capture.closed_token = Some(capture.item.as_ref().expect("new item").Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed.store(true, Ordering::Release);
                closed_wake();
                Ok(())
            }),
        )?);
        capture.frame_token = Some(capture.pool.as_ref().expect("new pool").FrameArrived(
            &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                wake();
                Ok(())
            }),
        )?);
        let session = capture.session.as_ref().expect("new session");
        session.SetIsCursorCaptureEnabled(false)?;
        session.SetMinUpdateInterval(TimeSpan { Duration: 166_667 })?;
        session.StartCapture()?;
        Ok(capture)
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn try_frame(&mut self) -> Result<Option<([u32; 2], i64)>> {
        let pool = self.pool.as_ref().context("frame pool already closed")?;
        let mut raw_frame = ptr::null_mut();
        // SAFETY: pool remains live; the ABI returns one owned frame or S_OK+null.
        unsafe {
            (Interface::vtable(pool).TryGetNextFrame)(Interface::as_raw(pool), &mut raw_frame)
                .ok()?
        };
        if raw_frame.is_null() {
            ensure!(!self.is_closed(), "source closed before first frame");
            return Ok(None);
        }
        // SAFETY: the non-null pointer is the owned reference transferred by WGC.
        let frame = unsafe { Direct3D11CaptureFrame::from_raw(raw_frame) };
        let metadata = (|| -> Result<_> {
            let size = frame.ContentSize()?;
            ensure!(
                size.Width > 0 && size.Height > 0,
                "first frame has empty size"
            );
            Ok((
                [size.Width as u32, size.Height as u32],
                frame.SystemRelativeTime()?.Duration,
            ))
        })();
        let released = frame.Close();
        // No native frame or borrowed surface survives the close experiment.
        drop(frame);
        released?;
        metadata.map(Some)
    }

    fn close_pool(&mut self) -> Result<()> {
        if let Some(pool) = self.pool.take() {
            let before = self.trace.stage("native_pool_close_begin", json!({}));
            let result = pool.Close();
            let after = self.trace.stage(
                "native_pool_close_end",
                json!({"error":result.as_ref().err().map(ToString::to_string)}),
            );
            drop(pool);
            before?;
            after?;
            result?;
        }
        Ok(())
    }

    fn close_session(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            let before = self.trace.stage("native_session_close_begin", json!({}));
            let result = session.Close();
            let after = self.trace.stage(
                "native_session_close_end",
                json!({"error":result.as_ref().err().map(ToString::to_string)}),
            );
            drop(session);
            before?;
            after?;
            result?;
        }
        Ok(())
    }

    fn release_item(&mut self) -> Result<()> {
        if let Some(item) = self.item.take() {
            let before = self.trace.stage("native_item_release_begin", json!({}));
            drop(item);
            let after = self.trace.stage("native_item_release_end", json!({}));
            before?;
            after?;
        }
        Ok(())
    }

    pub(super) fn close(&mut self) -> Result<()> {
        // Attempt every release even when an earlier operation returns an error.
        // A synchronous native hang remains visible at its own begin stage.
        let remove_frame = if let Some(token) = self.frame_token.take() {
            self.pool
                .as_ref()
                .expect("subscribed pool")
                .RemoveFrameArrived(token)
        } else {
            Ok(())
        };
        let remove_closed = if let Some(token) = self.closed_token.take() {
            self.item
                .as_ref()
                .expect("subscribed item")
                .RemoveClosed(token)
        } else {
            Ok(())
        };
        let release_early = if self.trace.close_order == CloseOrder::ItemFirst {
            self.release_item()
        } else {
            Ok(())
        };
        let (first, second) = if self.trace.close_order == CloseOrder::PoolFirst {
            let first = self.close_pool();
            (first, self.close_session())
        } else {
            let first = self.close_session();
            (first, self.close_pool())
        };
        let release_late = self.release_item();
        remove_frame?;
        remove_closed?;
        release_early?;
        first?;
        second?;
        release_late
    }
}

impl Drop for NativeCapture {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            let _ = self.trace.stage(
                "native_cleanup_failed",
                json!({"error":format!("{error:#}")}),
            );
        }
    }
}
