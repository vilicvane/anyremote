//! Owned WGC frames: GPU surfaces for streaming, explicit CPU copies for probes.

use std::{
    cell::RefCell,
    marker::PhantomData,
    ptr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, anyhow, ensure};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
            GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HMODULE, HWND},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::{
                D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIAdapter, IDXGIDevice},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
        },
    },
    core::{IInspectable, Interface},
};

const BUFFER_COUNT: i32 = 2;
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // Each successful RoInitialize, including S_FALSE, needs one matching
        // RoUninitialize on the same thread.
        unsafe { RoUninitialize() };
    }
}

thread_local! {
    static APARTMENT: RefCell<Option<Apartment>> = const { RefCell::new(None) };
}

/// Initialize this thread for WinRT capture. Repeated calls on this thread are
/// harmless. An existing STA apartment is reported as an error, not replaced.
pub fn initialize() -> Result<()> {
    APARTMENT.with(|slot| {
        let mut apartment = slot.borrow_mut();
        if apartment.is_none() {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
                .context("initialize WinRT MTA (capture must run on an MTA thread)")?;
            *apartment = Some(Apartment);
        }
        Ok(())
    })
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed, top-down BGRA8 pixels. Alpha is preserved.
    pub bgra: Vec<u8>,
    pub gpu: Option<anyremote_probe::gpu_video::Image>,
    /// WGC SystemRelativeTime: QPC-based time in 100 ns units, not UTC.
    pub timestamp_100ns: i64,
}

/// Owns one window or monitor capture. Keep it on its creating thread; the immediate D3D11
/// context and WinRT apartment lifetime belong to that thread.
pub struct WindowCapture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    closed_token: Option<i64>,
    frame_token: Option<i64>,
    closed: Arc<AtomicBool>,
    device: ID3D11Device,
    gpu_device: Arc<anyremote_probe::gpu_video::Device>,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    pool_size: SizeInt32,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    device_kind: &'static str,
    gpu_output: bool,
    acquire_staging: Option<ID3D11Texture2D>,
    minimum_update_interval_100ns: Option<i64>,
    timing: anyremote_probe::capture_timing::CaptureTiming,
    _thread_bound: PhantomData<Rc<()>>,
}

impl CapturedFrame {
    #[allow(dead_code)]
    pub fn into_pixels(self) -> anyremote_probe::gpu_video::Pixels {
        match self.gpu {
            Some(image) => anyremote_probe::gpu_video::Pixels::Gpu(image),
            None => self.bgra.into(),
        }
    }
}
impl WindowCapture {
    #[allow(dead_code)] // Only the streaming host reports per-stage timing.
    pub fn last_timing(&self) -> anyremote_probe::capture_timing::CaptureTiming {
        self.timing.clone()
    }
    /// Control whether WGC paints the source pointer into returned pixels.
    /// APP remoting disables it and carries cursor shape separately; observation
    /// probes keep the Windows default unless they explicitly call this method.
    #[allow(dead_code)]
    pub fn set_cursor_capture_enabled(&self, enabled: bool) -> Result<()> {
        self.session
            .SetIsCursorCaptureEnabled(enabled)
            .context("set WGC cursor capture policy")
    }

    /// WARP is a CPU renderer used when the guest has no usable GPU adapter.
    #[allow(dead_code)] // The standalone observation harness does not report it yet.
    pub fn device_kind(&self) -> &'static str {
        self.device_kind
    }

    /// True once WGC reports that this capture item has closed. This state is
    /// terminal for this instance; a later capture needs a new WindowCapture.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn new(hwnd: HWND, include_secondary: bool) -> Result<Self> {
        Self::new_configured(hwnd, include_secondary, None, None, 0)
    }

    /// Choose the cursor policy before StartCapture, so even the first queued
    /// frame has the requested policy.
    #[allow(dead_code)]
    pub fn new_with_cursor_capture(
        hwnd: HWND,
        include_secondary: bool,
        cursor_enabled: bool,
    ) -> Result<Self> {
        Self::new_configured(hwnd, include_secondary, Some(cursor_enabled), None, 0)
    }

    /// WGC invokes this notification from its worker thread. The callback must
    /// only wake the capture owner; D3D access remains on the creating thread.
    #[allow(dead_code)]
    pub fn new_event_driven(
        hwnd: HWND,
        cursor_enabled: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::new_event_driven_with_secondary(hwnd, false, cursor_enabled, wake)
    }

    /// Secondary composition is an explicit diagnostic option. Independent
    /// window streams normally leave it disabled to avoid double composition.
    #[allow(dead_code)]
    pub fn new_event_driven_with_secondary(
        hwnd: HWND,
        include_secondary: bool,
        cursor_enabled: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::new_configured(
            hwnd,
            include_secondary,
            Some(cursor_enabled),
            Some(Arc::new(wake)),
            0,
        )
    }

    #[allow(dead_code)] // Streaming host only; observation probes remain uncapped.
    pub fn new_rate_limited(
        hwnd: HWND,
        max_fps: u16,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::new_configured(hwnd, false, Some(false), Some(Arc::new(wake)), max_fps)
    }

    #[allow(dead_code)]
    pub fn has_native_rate_control(&self) -> bool {
        self.minimum_update_interval_100ns.is_some()
    }

    fn new_configured(
        hwnd: HWND,
        include_secondary: bool,
        cursor_enabled: Option<bool>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        max_fps: u16,
    ) -> Result<Self> {
        ensure!(!hwnd.0.is_null(), "capture HWND must not be null");
        Self::new_item_configured(
            |interop| unsafe { interop.CreateForWindow(hwnd) }.context("create WGC item for HWND"),
            include_secondary,
            cursor_enabled,
            wake,
            max_fps,
        )
    }

    /// Capture the composed monitor image, including unrelated applications and
    /// the shell. This does not grant access to another Windows desktop.
    #[allow(dead_code)] // Whole-session feasibility probe; not an APP target.
    pub fn new_monitor_event_driven(
        monitor: windows::Win32::Graphics::Gdi::HMONITOR,
        max_fps: u16,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(!monitor.0.is_null(), "capture monitor must not be null");
        Self::new_item_configured(
            |interop| {
                unsafe { interop.CreateForMonitor(monitor) }.context("create WGC item for monitor")
            },
            false,
            Some(true),
            Some(Arc::new(wake)),
            max_fps,
        )
    }

    fn new_item_configured(
        create_item: impl FnOnce(&IGraphicsCaptureItemInterop) -> Result<GraphicsCaptureItem>,
        include_secondary: bool,
        cursor_enabled: Option<bool>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        max_fps: u16,
    ) -> Result<Self> {
        let interval = anyremote_probe::frame_pacing::interval_100ns(max_fps)?;
        initialize()?;
        ensure!(
            GraphicsCaptureSession::IsSupported().context("query WGC support")?,
            "Windows Graphics Capture is unavailable in this environment"
        );

        let mut device = None;
        let mut context = None;
        let hardware_result = unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT
                    | windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        let device_kind = if hardware_result.is_ok() {
            "hardware"
        } else {
            device = None;
            context = None;
            unsafe {
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .with_context(|| {
                format!(
                    "create WARP D3D11 device after hardware failure: {:?}",
                    hardware_result.err()
                )
            })?;
            "warp"
        };
        let device = device.context("D3D11CreateDevice returned no device")?;
        let gpu_device = anyremote_probe::gpu_video::Device::from_raw(device.clone())?;
        let context = context.context("D3D11CreateDevice returned no immediate context")?;
        let dxgi_device: IDXGIDevice = device.cast().context("query IDXGIDevice")?;
        let winrt_device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .context("wrap D3D11 device for WinRT")?
                .cast()
                .context("query WinRT IDirect3DDevice")?;
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("activate GraphicsCaptureItem interop")?;
        let item = create_item(&interop)?;
        let size = item.Size().context("read initial capture size")?;
        ensure!(
            size.Width > 0 && size.Height > 0,
            "capture window has no usable size ({} x {})",
            size.Width,
            size.Height
        );
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            PIXEL_FORMAT,
            BUFFER_COUNT,
            size,
        )
        .context("create free-threaded WGC frame pool")?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(session) => session,
            Err(error) => {
                let _ = pool.Close();
                return Err(error).context("create WGC session");
            }
        };
        // Construct the owner before further fallible calls so partial startup
        // also closes the session and pool.
        let mut capture = Self {
            session,
            pool,
            item,
            closed_token: None,
            frame_token: None,
            closed: Arc::new(AtomicBool::new(false)),
            device,
            gpu_device,
            context,
            winrt_device,
            pool_size: size,
            staging: None,
            device_kind,
            gpu_output: false,
            acquire_staging: None,
            minimum_update_interval_100ns: None,
            timing: Default::default(),
            _thread_bound: PhantomData,
        };
        let closed = Arc::clone(&capture.closed);
        let closed_wake = wake.clone();
        capture.closed_token = Some(
            capture
                .item
                .Closed(
                    &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                        closed.store(true, Ordering::Release);
                        if let Some(wake) = &closed_wake {
                            wake();
                        }
                        Ok(())
                    }),
                )
                .context("subscribe to capture item closure")?,
        );
        if let Some(wake) = wake {
            capture.frame_token = Some(
                capture
                    .pool
                    .FrameArrived(
                        &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                            move |_, _| {
                                wake();
                                Ok(())
                            },
                        ),
                    )
                    .context("subscribe to WGC frame arrival")?,
            );
        }
        if include_secondary {
            capture
                .session
                .SetIncludeSecondaryWindows(true)
                .context("enable secondary windows (requires Windows 11 24H2 or later)")?;
        }
        if let Some(enabled) = cursor_enabled {
            capture.set_cursor_capture_enabled(enabled)?;
        }
        // Let Windows limit capture production before copies and encoding.
        // Older Windows lacks this interface; the host's capture worker uses
        // a pending-frame deadline instead, never dropping the final update.
        match capture
            .session
            .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: interval })
        {
            Ok(()) => {
                capture.minimum_update_interval_100ns =
                    Some(capture.session.MinUpdateInterval()?.Duration);
            }
            Err(error) if error.code() == windows::Win32::Foundation::E_NOINTERFACE => {}
            Err(error) => return Err(error).context("set WGC capture interval"),
        }
        capture
            .session
            .StartCapture()
            .context("start WGC session")?;
        Ok(capture)
    }

    /// None means there is no new frame, or a resize has temporarily outgrown
    /// the old pool. API errors and source closure remain errors. CPU readback
    /// of an available frame can block while the GPU finishes the copy.
    pub fn try_next_frame(&mut self) -> Result<Option<CapturedFrame>> {
        match self.take_frame()? {
            Some(frame) => self.finish_frame(frame),
            None => Ok(None),
        }
    }

    /// Drop older queued surfaces before CPU readback. At most the two pool
    /// buffers are consumed, so a continuously painting APP cannot starve input.
    #[allow(dead_code)]
    pub fn try_latest_frame(&mut self) -> Result<Option<CapturedFrame>> {
        self.try_latest_image(false)
    }
    #[allow(dead_code)]
    pub fn try_latest_image(&mut self, gpu: bool) -> Result<Option<CapturedFrame>> {
        self.gpu_output = gpu;
        let began = Instant::now();
        self.timing = anyremote_probe::capture_timing::CaptureTiming {
            device: self.device_kind.into(),
            minimum_update_interval_100ns: self.minimum_update_interval_100ns,
            ..Default::default()
        };
        let mut newest = None;
        for _ in 0..BUFFER_COUNT {
            let Some(frame) = self.take_frame()? else {
                break;
            };
            if let Some(previous) = newest.replace(frame) {
                previous.close().context("discard superseded WGC surface")?;
            }
        }
        self.timing.acquire_us = began.elapsed().as_micros() as u64;
        match newest {
            Some(frame) => self.finish_frame(frame),
            None => Ok(None),
        }
    }

    fn take_frame(&mut self) -> Result<Option<CaptureFrame>> {
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "capture source has closed"
        );

        // The WinRT ABI returns S_OK + null for an empty pool. The generated
        // Rust method converts null into E_POINTER, losing the distinction
        // between no frame and an actual API failure. Preserve it here.
        let mut raw_frame = ptr::null_mut();
        unsafe {
            (Interface::vtable(&self.pool).TryGetNextFrame)(
                Interface::as_raw(&self.pool),
                &mut raw_frame,
            )
            .ok()
        }
        .context("get next WGC frame")?;
        if raw_frame.is_null() {
            ensure!(
                !self.closed.load(Ordering::Acquire),
                "capture source has closed"
            );
            return Ok(None);
        }
        // The ABI transfers one interface reference to this owner.
        let frame = CaptureFrame(
            unsafe { Direct3D11CaptureFrame::from_raw(raw_frame) },
            false,
        );
        Ok(Some(frame))
    }

    fn finish_frame(&mut self, frame: CaptureFrame) -> Result<Option<CapturedFrame>> {
        let content_size = frame.0.ContentSize().context("read frame content size")?;
        if content_size.Width <= 0 || content_size.Height <= 0 {
            // Minimize/transition frames cannot provide a usable image. Do not
            // reuse old pixels or create a zero-sized frame pool.
            return Ok(None);
        }
        let size_changed = content_size != self.pool_size;
        let result = self.read_frame(&frame.0, content_size);
        // Recreate discards outstanding frame surfaces. Return the current
        // frame to WGC before changing the pool.
        frame.close().context("release WGC frame")?;
        if size_changed {
            self.pool
                .Recreate(&self.winrt_device, PIXEL_FORMAT, BUFFER_COUNT, content_size)
                .context("resize WGC frame pool")?;
            self.pool_size = content_size;
        }
        result
    }

    fn read_frame(
        &mut self,
        frame: &Direct3D11CaptureFrame,
        size: SizeInt32,
    ) -> Result<Option<CapturedFrame>> {
        let width = size.Width as u32;
        let height = size.Height as u32;
        let timestamp_100ns = frame
            .SystemRelativeTime()
            .context("read frame timestamp")?
            .Duration;
        let access: IDirect3DDxgiInterfaceAccess = frame
            .Surface()
            .context("get captured surface")?
            .cast()
            .context("query captured surface DXGI access")?;
        let texture: ID3D11Texture2D =
            unsafe { access.GetInterface() }.context("get captured D3D11 texture")?;
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut source_desc) };
        ensure!(
            source_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
            "unexpected WGC texture format: {:?}",
            source_desc.Format
        );
        ensure!(
            source_desc.SampleDesc.Count == 1,
            "multisampled WGC textures are unsupported"
        );
        if width > source_desc.Width || height > source_desc.Height {
            // On growth ContentSize can exceed the old buffer. The caller
            // recreates the pool; do not advertise an incomplete image.
            return Ok(None);
        }
        if self.gpu_output {
            let began = Instant::now();
            // GPU-PV shared WGC surfaces can expose old pixels to an immediate
            // GPU-to-GPU copy. Complete a source read before taking ownership.
            // This is a GPU dependency wait, not a frame pacing delay: only one
            // texel is staged and no color plane passes through the CPU.
            if source_desc.MiscFlags
                & windows::Win32::Graphics::Direct3D11::D3D11_RESOURCE_MISC_SHARED.0 as u32
                != 0
            {
                if self.acquire_staging.is_none() {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: 1,
                        Height: 1,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: source_desc.Format,
                        SampleDesc: source_desc.SampleDesc,
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..Default::default()
                    };
                    unsafe {
                        self.device.CreateTexture2D(
                            &desc,
                            None,
                            Some(&mut self.acquire_staging),
                        )?;
                    }
                }
                let staging = self
                    .acquire_staging
                    .as_ref()
                    .context("Missing capture acquire surface")?;
                let region = D3D11_BOX {
                    left: width / 2,
                    top: height / 2,
                    right: width / 2 + 1,
                    bottom: height / 2 + 1,
                    back: 1,
                    ..Default::default()
                };
                let _guard = self.gpu_device.lock();
                unsafe {
                    self.context.CopySubresourceRegion(
                        staging,
                        0,
                        0,
                        0,
                        0,
                        &texture,
                        0,
                        Some(&region),
                    );
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .context("Acquire shared capture pixels")?;
                    self.context.Unmap(staging, 0);
                }
            }
            self.timing.map_wait_us = began.elapsed().as_micros() as u64;
            let began = Instant::now();
            let image = anyremote_probe::gpu_video::Image::copy_from(
                self.gpu_device.clone(),
                &texture,
                0,
                [width, height],
            )?;
            self.timing.copy_submit_us = began.elapsed().as_micros() as u64;
            return Ok(Some(CapturedFrame {
                width,
                height,
                bgra: vec![],
                gpu: Some(image),
                timestamp_100ns,
            }));
        }
        let row_bytes = (width as usize)
            .checked_mul(4)
            .context("capture row size overflow")?;
        let byte_count = row_bytes
            .checked_mul(height as usize)
            .context("capture buffer size overflow")?;

        if !matches!(&self.staging, Some((w, h, _)) if *w == width && *h == height) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: source_desc.Format,
                SampleDesc: source_desc.SampleDesc,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
                .context("create CPU staging texture")?;
            self.staging = Some((
                width,
                height,
                staging.context("no staging texture returned")?,
            ));
        }
        let staging = &self.staging.as_ref().context("missing staging texture")?.2;
        let source_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        let copy_started = Instant::now();
        unsafe {
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, 0, Some(&source_box));
        }
        self.timing.copy_submit_us = copy_started.elapsed().as_micros() as u64;
        let map_started = Instant::now();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .context("map captured pixels for CPU readback")?;
        self.timing.map_wait_us = map_started.elapsed().as_micros() as u64;
        let _unmap = MappedTexture {
            context: &self.context,
            texture: staging,
        };
        ensure!(
            !mapped.pData.is_null(),
            "D3D11 Map returned a null pixel pointer"
        );
        ensure!(
            mapped.RowPitch as usize >= row_bytes,
            "invalid D3D11 row pitch"
        );
        let cpu_started = Instant::now();
        let mut bgra: Vec<u8> = Vec::new();
        bgra.try_reserve_exact(byte_count)
            .map_err(|error| anyhow!("allocate capture buffer: {error}"))?;
        for y in 0..height as usize {
            // Read only ContentSize, excluding undefined pixels and GPU row
            // padding. Map's allocation remains alive until _unmap is dropped.
            unsafe {
                ptr::copy_nonoverlapping(
                    mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                    bgra.as_mut_ptr().add(y * row_bytes),
                    row_bytes,
                );
            }
        }
        // Every byte in the reserved allocation has now been initialized by
        // the row copies. Do not zero a full image just to overwrite it.
        unsafe { bgra.set_len(byte_count) };
        self.timing.cpu_copy_us = cpu_started.elapsed().as_micros() as u64;
        Ok(Some(CapturedFrame {
            width,
            height,
            bgra,
            gpu: None,
            timestamp_100ns,
        }))
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        if let Some(token) = self.frame_token.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        if let Some(token) = self.closed_token.take() {
            let _ = self.item.RemoveClosed(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct CaptureFrame(Direct3D11CaptureFrame, bool);

impl CaptureFrame {
    fn close(mut self) -> windows::core::Result<()> {
        // Drop still runs if Close fails, giving best-effort cleanup on error.
        self.0.Close()?;
        self.1 = true;
        Ok(())
    }
}

impl Drop for CaptureFrame {
    fn drop(&mut self) {
        if !self.1 {
            let _ = self.0.Close();
        }
    }
}

struct MappedTexture<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}
