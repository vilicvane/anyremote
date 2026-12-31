use std::{
    marker::PhantomData,
    ptr,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::{Device, DeviceKind, Image};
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
    Wdk::Graphics::Direct3D::{
        D3DKMT_ADAPTERTYPE, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID,
        D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid,
        D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERTYPE,
    },
    Win32::{
        Foundation::{
            E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, ERROR_INVALID_STATE,
            ERROR_INVALID_WINDOW_HANDLE,
        },
        Graphics::{
            Direct3D11::{
                D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
            },
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice},
        },
        System::{
            Com::CoIncrementMTAUsage,
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
                RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
            },
        },
        UI::WindowsAndMessaging::{IsWindow, IsWindowVisible},
    },
    core::{GUID, HRESULT, IInspectable, Interface},
};

unsafe extern "C" {
    fn anyremote_wgc_create_for_window(
        interop: *mut std::ffi::c_void,
        hwnd: windows::Win32::Foundation::HWND,
        iid: *const GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> HRESULT;
    fn anyremote_wgc_create_for_monitor(
        interop: *mut std::ffi::c_void,
        monitor: windows::Win32::Graphics::Gdi::HMONITOR,
        iid: *const GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> HRESULT;
}

fn create_capture_item(
    interop: &IGraphicsCaptureItemInterop,
    target: crate::Target,
) -> windows::core::Result<GraphicsCaptureItem> {
    let mut raw = ptr::null_mut();
    // SAFETY: `interop` is a live COM pointer matching `IGraphicsCaptureItemInterop`;
    // the C++ wrapper catches Win10's leaked 0xE06D7363 exception and converts it
    // to E_INVALIDARG, writing an owned `GraphicsCaptureItem` ABI pointer on S_OK.
    let hr = unsafe {
        match target {
            crate::Target::Window(hwnd) => anyremote_wgc_create_for_window(
                interop.as_raw(),
                hwnd,
                &GraphicsCaptureItem::IID,
                &mut raw,
            ),
            crate::Target::Monitor(monitor) => anyremote_wgc_create_for_monitor(
                interop.as_raw(),
                monitor,
                &GraphicsCaptureItem::IID,
                &mut raw,
            ),
        }
    };
    hr.ok()?;
    if raw.is_null() {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }
    // SAFETY: S_OK + non-null `raw` transfers one COM reference to `GraphicsCaptureItem`.
    Ok(unsafe { GraphicsCaptureItem::from_raw(raw) })
}

const BUFFER_COUNT: i32 = 2;
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
// `D3DKMT_ADAPTERTYPE::Paravirtualized` (bit 7 in WDK `d3dkmthk.h`).
const D3DKMT_ADAPTERTYPE_PARAVIRTUALIZED: u32 = 1 << 7;

fn query_adapter_type_flags(dxgi_device: &IDXGIDevice) -> Result<u32> {
    // SAFETY: read-only DXGI adapter descriptor query on a live device.
    let desc = unsafe { dxgi_device.GetAdapter()?.GetDesc()? };
    let mut open = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: desc.AdapterLuid,
        hAdapter: 0,
    };
    // SAFETY: `open` is valid stack storage for `D3DKMTOpenAdapterFromLuid`.
    let open_status = unsafe { D3DKMTOpenAdapterFromLuid(&mut open) };
    ensure!(
        open_status.is_ok(),
        "D3DKMTOpenAdapterFromLuid failed: 0x{:08x}",
        open_status.0 as u32
    );

    let mut adapter_type = D3DKMT_ADAPTERTYPE::default();
    let mut query = D3DKMT_QUERYADAPTERINFO {
        hAdapter: open.hAdapter,
        Type: KMTQAITYPE_ADAPTERTYPE,
        pPrivateDriverData: (&mut adapter_type as *mut D3DKMT_ADAPTERTYPE).cast(),
        PrivateDriverDataSize: std::mem::size_of::<D3DKMT_ADAPTERTYPE>() as u32,
    };
    // SAFETY: `open.hAdapter` is open and `adapter_type` matches `KMTQAITYPE_ADAPTERTYPE`.
    let query_status = unsafe { D3DKMTQueryAdapterInfo(&mut query) };
    let close = D3DKMT_CLOSEADAPTER {
        hAdapter: open.hAdapter,
    };
    // SAFETY: closes the adapter handle opened above.
    unsafe {
        let _ = D3DKMTCloseAdapter(&close);
    }
    ensure!(
        query_status.is_ok(),
        "D3DKMTQueryAdapterInfo(KMTQAITYPE_ADAPTERTYPE) failed: 0x{:08x}",
        query_status.0 as u32
    );
    // SAFETY: `D3DKMT_ADAPTERTYPE_0::Value` is the raw 32-bit bitfield union member.
    Ok(unsafe { adapter_type.Anonymous.Value })
}

fn is_paravirtualized_flags(flags: u32) -> bool {
    flags & D3DKMT_ADAPTERTYPE_PARAVIRTUALIZED != 0
}

fn requires_gpupv_shared_acquire(dxgi_device: &IDXGIDevice) -> bool {
    // Default conservatively to `true` only if the WDDM adapter-type query fails,
    // so bare-metal GPUs skip the synchronous staging Map while Hyper-V GPU-PV
    // keeps its shared-surface visibility fence.
    query_adapter_type_flags(dxgi_device).map_or(true, is_paravirtualized_flags)
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // Each successful RoInitialize, including S_FALSE, needs one matching
        // RoUninitialize on the same thread.
        // SAFETY: paired with one successful RoInitialize on this !Send owner thread.
        unsafe { RoUninitialize() };
    }
}

static PROCESS_MTA_PIN: OnceLock<usize> = OnceLock::new();

fn pin_process_mta() {
    let _ = PROCESS_MTA_PIN.get_or_init(|| {
        // SAFETY: `CoIncrementMTAUsage` keeps the process-wide COM/WinRT MTA
        // alive across per-thread `RoUninitialize()` cycles so `windows-rs`'s
        // process-static `FactoryCache` pointers (such as
        // `GraphicsCaptureSession::IsSupported` and `Direct3D11CaptureFramePool`)
        // never dangle after the last capture drops (0xC0000005 on Win10 19044).
        unsafe { CoIncrementMTAUsage().map_or(0, |cookie| cookie.0 as usize) }
    });
}

fn initialize() -> Result<Apartment> {
    // SAFETY: the returned Apartment owns the reference; an existing STA fails unchanged.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.context("initialize capture MTA")?;
    pin_process_mta();
    Ok(Apartment)
}

pub struct CapturedFrame {
    pub gpu: Image,
    /// WGC SystemRelativeTime: QPC-based time in 100 ns units, not UTC.
    pub timestamp_100ns: i64,
}

/// Owns one window or monitor capture. Keep it on its creating thread; the immediate D3D11
/// context and WinRT apartment lifetime belong to that thread.
pub struct WindowCapture {
    session: GraphicsCaptureSession,
    session_failed: bool,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    closed_token: Option<i64>,
    frame_token: Option<i64>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    closed: Arc<AtomicBool>,
    gpu_device: Arc<Device>,
    winrt_device: IDirect3DDevice,
    pool_size: SizeInt32,
    requires_shared_acquire: bool,
    acquire_staging: Option<ID3D11Texture2D>,
    _thread_bound: PhantomData<Rc<()>>,
    _apartment: Apartment,
}

pub(crate) fn classify_create_target_error(
    target: crate::Target,
    error: windows::core::Error,
) -> crate::Error {
    classify_target_error(target, error, "create capture target")
}

pub(crate) fn classify_session_start_error(
    target: crate::Target,
    error: windows::core::Error,
    context: &'static str,
) -> crate::Error {
    classify_target_error(target, error, context)
}

fn classify_target_error(
    target: crate::Target,
    error: windows::core::Error,
    context: &'static str,
) -> crate::Error {
    let code = error.code();
    let invalid_state = code == HRESULT::from_win32(ERROR_INVALID_STATE.0);
    let invalid_target =
        code == E_INVALIDARG || code == HRESULT::from_win32(ERROR_INVALID_WINDOW_HANDLE.0);
    let source = anyhow::Error::from(error).context(context);
    if !invalid_target && !invalid_state {
        return crate::Error::platform(source);
    }
    match target {
        crate::Target::Window(hwnd) => {
            // Transient popups/tooltips can close or become uncapturable in DWM
            // right between CreateForWindow and StartCapture, yielding
            // ERROR_INVALID_STATE (0x8007139F) even before IsWindowVisible clears.
            if invalid_state {
                return crate::Error::source_closed(source);
            }
            // SAFETY: read-only HWND validity and visibility probes on the target handle.
            let live_visible =
                unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() };
            if live_visible {
                crate::Error::invalid_source(source)
            } else {
                crate::Error::source_closed(source)
            }
        }
        crate::Target::Monitor(_) => crate::Error::source_closed(source),
    }
}

fn is_optional_session_api_unsupported(error: &windows::core::Error) -> bool {
    matches!(error.code(), E_NOINTERFACE | E_NOTIMPL)
}

impl WindowCapture {
    /// Control whether WGC paints the source pointer into returned pixels.
    /// APP remoting disables it and carries cursor shape separately; observation
    /// probes keep the Windows default unless they explicitly call this method.
    pub fn set_cursor_capture_enabled(&self, enabled: bool) -> Result<()> {
        self.session
            .SetIsCursorCaptureEnabled(enabled)
            .context("set WGC cursor capture policy")
    }

    /// Dynamically adjust WGC's minimum update interval on this live session.
    /// No-ops on Windows 10 and Windows 11 builds before 24H2 where
    /// `IGraphicsCaptureSession5::MinUpdateInterval` is unavailable.
    pub fn set_max_fps(&self, max_fps: u16) -> Result<()> {
        let interval = crate::rate::interval_100ns(max_fps);
        match self
            .session
            .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: interval })
        {
            Ok(()) => Ok(()),
            Err(error) if is_optional_session_api_unsupported(&error) => Ok(()),
            Err(error) => Err(error).context("set WGC update interval"),
        }
    }

    /// WARP is a CPU renderer used when the guest has no usable GPU adapter.
    pub fn device_kind(&self) -> DeviceKind {
        self.gpu_device.kind()
    }

    /// True once WGC reports that this capture item has closed. This state is
    /// terminal for this instance; a later capture needs a new WindowCapture.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn start(
        device: Arc<Device>,
        target: crate::Target,
        options: crate::Options,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> std::result::Result<Self, crate::Error> {
        Self::new_item_configured(
            device,
            Some(target),
            |interop| {
                create_capture_item(interop, target)
                    .map_err(|error| classify_create_target_error(target, error))
            },
            options.include_secondary_windows,
            Some(options.cursor),
            Some(wake),
            options.max_fps,
        )
    }

    fn new_item_configured(
        gpu_device: Arc<Device>,
        target: Option<crate::Target>,
        create_item: impl FnOnce(
            &IGraphicsCaptureItemInterop,
        ) -> std::result::Result<GraphicsCaptureItem, crate::Error>,
        include_secondary: bool,
        cursor_enabled: Option<bool>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        max_fps: u16,
    ) -> std::result::Result<Self, crate::Error> {
        let interval = crate::rate::interval_100ns(max_fps);
        let apartment = initialize().map_err(crate::Error::platform)?;
        let supported = GraphicsCaptureSession::IsSupported()
            .context("query WGC support")
            .map_err(crate::Error::platform)?;
        if !supported {
            return Err(crate::Error::platform(anyhow::anyhow!(
                "Windows Graphics Capture is unavailable in this environment"
            )));
        }

        let dxgi_device: IDXGIDevice = gpu_device
            .raw()
            .cast()
            .context("query IDXGIDevice")
            .map_err(crate::Error::platform)?;
        let requires_shared_acquire = requires_gpupv_shared_acquire(&dxgi_device);
        let winrt_device: IDirect3DDevice =
            // SAFETY: dxgi_device remains alive; the API returns an owned WinRT wrapper.
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .context("wrap D3D11 device for WinRT")
                .map_err(crate::Error::platform)?
                .cast()
                .context("query WinRT IDirect3DDevice")
                .map_err(crate::Error::platform)?;
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("activate GraphicsCaptureItem interop")
                .map_err(crate::Error::platform)?;
        let item = create_item(&interop)?;
        let size = item
            .Size()
            .context("read initial capture size")
            .map_err(crate::Error::platform)?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(crate::Error::source_closed(anyhow::anyhow!(
                "capture window has no usable size ({} x {})",
                size.Width,
                size.Height
            )));
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            PIXEL_FORMAT,
            BUFFER_COUNT,
            size,
        )
        .context("create free-threaded WGC frame pool")
        .map_err(crate::Error::platform)?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(session) => session,
            Err(error) => {
                let _ = pool.Close();
                return Err(match target {
                    Some(target) => {
                        classify_session_start_error(target, error, "create WGC session")
                    }
                    None => crate::Error::platform(
                        anyhow::Error::from(error).context("create WGC session"),
                    ),
                });
            }
        };
        // Construct the owner before further fallible calls so partial startup
        // also closes the session and pool.
        let mut capture = Self {
            session,
            session_failed: false,
            pool,
            item,
            closed_token: None,
            frame_token: None,
            wake: wake.clone(),
            closed: Arc::new(AtomicBool::new(false)),
            gpu_device,
            winrt_device,
            pool_size: size,
            requires_shared_acquire,
            acquire_staging: None,
            _thread_bound: PhantomData,
            _apartment: apartment,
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
                .context("subscribe to capture item closure")
                .map_err(crate::Error::platform)?,
        );
        capture
            .subscribe_frame_arrival()
            .map_err(crate::Error::platform)?;
        if include_secondary {
            capture
                .session
                .SetIncludeSecondaryWindows(true)
                .context("enable secondary windows (requires Windows 11 24H2 or later)")
                .map_err(crate::Error::platform)?;
        }
        if let Some(enabled) = cursor_enabled {
            capture
                .set_cursor_capture_enabled(enabled)
                .map_err(crate::Error::platform)?;
        }
        // Suppress Windows 11's WGC capture indicator border whenever the OS
        // permits it (Windows 11 21H2+ desktop apps). Older builds or strict
        // policies may reject the property; keep capture functional either way.
        let _ = capture.session.SetIsBorderRequired(false);
        // Native frame-rate pacing (`IGraphicsCaptureSession5::MinUpdateInterval`)
        // requires Windows 11 24H2+. On Windows 10 and earlier Windows 11 builds
        // skip the optional property and let WGC run at its native cadence.
        if let Err(error) = capture
            .session
            .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: interval })
            && !is_optional_session_api_unsupported(&error)
        {
            return Err(crate::Error::platform(
                anyhow::Error::from(error).context("set native capture interval"),
            ));
        }
        if let Err(error) = capture.session.StartCapture() {
            if capture.is_closed() {
                return Err(crate::Error::source_closed(
                    anyhow::Error::from(error).context("start WGC session"),
                ));
            }
            return Err(match target {
                Some(target) => classify_session_start_error(target, error, "start WGC session"),
                None => {
                    crate::Error::platform(anyhow::Error::from(error).context("start WGC session"))
                }
            });
        }
        Ok(capture)
    }

    fn subscribe_frame_arrival(&mut self) -> Result<()> {
        if let Some(wake) = self.wake.clone() {
            self.frame_token = Some(
                self.pool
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
        Ok(())
    }

    pub fn try_latest_image(&mut self) -> Result<Option<CapturedFrame>> {
        let mut newest = None;
        for _ in 0..BUFFER_COUNT {
            let Some(frame) = self.take_frame()? else {
                break;
            };
            if let Some(previous) = newest.replace(frame) {
                previous.close().context("discard superseded WGC surface")?;
            }
        }
        match newest {
            Some(frame) => self.finish_frame(frame),
            None => Ok(None),
        }
    }

    fn take_frame(&mut self) -> Result<Option<CaptureFrame>> {
        ensure!(
            !self.session_failed,
            "WGC session restart failed; start a new capture before requesting frames"
        );
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "capture source has closed"
        );

        // The WinRT ABI returns S_OK + null for an empty pool. The generated
        // Rust method converts null into E_POINTER, losing the distinction
        // between no frame and an actual API failure. Preserve it here.
        let mut raw_frame = ptr::null_mut();
        // SAFETY: pool is a live interface; the ABI writes one owned frame reference or null.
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
            // SAFETY: non-null raw_frame is the single reference transferred by TryGetNextFrame.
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
            // Recreate is destructive. If it fails, subsequent reads must keep
            // reporting a broken capture rather than silently exposing an empty pool.
            self.session_failed = true;
            if matches!(&result, Ok(None)) {
                // A clipped growth frame may be the static window's only new
                // frame. Recreate alone does not request an initial snapshot.
                // Reserve modest +64 px headroom on growth so continuously
                // resizing popups (such as browser tab hover cards switching
                // between tab heights) do not restart the WGC session on every
                // intermediate step.
                let next_pool = SizeInt32 {
                    Width: self
                        .pool_size
                        .Width
                        .max(content_size.Width.saturating_add(64)),
                    Height: self
                        .pool_size
                        .Height
                        .max(content_size.Height.saturating_add(64)),
                };
                self.restart_after_incomplete_growth(next_pool)?;
            } else if u64::from(self.pool_size.Width.max(0) as u32)
                .saturating_mul(u64::from(self.pool_size.Height.max(0) as u32))
                > 512 * 512
                && (content_size.Width.saturating_mul(2) < self.pool_size.Width
                    || content_size.Height.saturating_mul(2) < self.pool_size.Height)
            {
                // `read_frame` already crops strictly to `content_size`. Never
                // shrink small popup pools (<= 512x512, <1 MiB VRAM) so hover
                // cards toggling between text-only (~80 px) and thumbnail
                // (~300 px) heights never trigger WGC session restarts; shrink
                // larger window pools only when content contracts below half.
                self.pool
                    .Recreate(&self.winrt_device, PIXEL_FORMAT, BUFFER_COUNT, content_size)
                    .context("resize WGC frame pool")?;
                self.pool_size = content_size;
            }
            self.session_failed = false;
        }
        result
    }

    fn restart_after_incomplete_growth(&mut self, size: SizeInt32) -> Result<()> {
        // Any failure after the incomplete frame was discarded must remain an
        // observable failure, including a failed settings query below.
        self.session_failed = true;
        // Read actual session settings so a cursor policy changed after start
        // survives too. Keep the same item and GPU resources. A frame pool
        // cannot create a replacement session after its first session closes,
        // so replace the producer, pool and arrival subscription together.
        let cursor = self
            .session
            .IsCursorCaptureEnabled()
            .context("read WGC cursor policy")?;
        let secondary = match self.session.IncludeSecondaryWindows() {
            Ok(enabled) => Some(enabled),
            Err(error) if is_optional_session_api_unsupported(&error) => None,
            Err(error) => return Err(error).context("read WGC secondary-window policy"),
        };
        let border = self.session.IsBorderRequired().ok();
        let interval = match self.session.MinUpdateInterval() {
            Ok(interval) => Some(interval),
            Err(error) if is_optional_session_api_unsupported(&error) => None,
            Err(error) => return Err(error).context("read WGC update interval"),
        };
        // Do not let a partially failed restart turn into a silent empty pool.
        // The original error is returned now, and later reads remain failures.
        if let Some(token) = self.frame_token {
            self.pool
                .RemoveFrameArrived(token)
                .context("unsubscribe old WGC frame pool")?;
            self.frame_token = None;
        }
        self.session
            .Close()
            .context("close WGC session after incomplete growth")?;
        self.pool
            .Close()
            .context("close WGC frame pool after incomplete growth")?;
        self.pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &self.winrt_device,
            PIXEL_FORMAT,
            BUFFER_COUNT,
            size,
        )
        .context("create replacement WGC frame pool")?;
        self.pool_size = size;
        self.session = self
            .pool
            .CreateCaptureSession(&self.item)
            .context("recreate WGC session after incomplete growth")?;
        // Install ownership before configuring so Drop also closes any session
        // whose property application or StartCapture fails.
        self.subscribe_frame_arrival()?;
        self.session
            .SetIsCursorCaptureEnabled(cursor)
            .context("restore WGC cursor policy")?;
        if let Some(secondary) = secondary {
            self.session
                .SetIncludeSecondaryWindows(secondary)
                .context("restore WGC secondary-window policy")?;
        }
        if let Some(border) = border {
            let _ = self.session.SetIsBorderRequired(border);
        }
        if let Some(interval) = interval {
            self.session
                .SetMinUpdateInterval(interval)
                .context("restore WGC update interval")?;
        }
        self.session
            .StartCapture()
            .context("restart WGC capture after incomplete growth")?;
        self.session_failed = false;
        Ok(())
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
            // SAFETY: the live frame surface implements this accessor; the inferred interface is ID3D11Texture2D.
            unsafe { access.GetInterface() }.context("get captured D3D11 texture")?;
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: source_desc is initialized output storage and texture remains owned.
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
        {
            // GPU-PV shared WGC surfaces can expose old pixels to an immediate
            // GPU-to-GPU copy. Complete a source read before taking ownership
            // only on paravirtualized adapters; bare-metal D3D11 honors WGC
            // shared-surface synchronization on the GPU timeline without a
            // synchronous CPU-blocking `Map`.
            if self.requires_shared_acquire
                && source_desc.MiscFlags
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
                    // SAFETY: the initialized 1x1 staging descriptor requests no initial pixel pointer.
                    unsafe {
                        self.gpu_device.raw().CreateTexture2D(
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
                self.gpu_device.with_context(|context| -> Result<()> {
                    // SAFETY: both textures remain owned; the box is one in-bounds texel, and Map is paired with Unmap under the device lock.
                    unsafe {
                        context.CopySubresourceRegion(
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
                        context
                            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            .context("Acquire shared capture pixels")?;
                        context.Unmap(staging, 0);
                    }
                    Ok(())
                })?;
            }
            let image = Image::copy_from(self.gpu_device.clone(), &texture, 0, [width, height])?;
            Ok(Some(CapturedFrame {
                gpu: image,
                timestamp_100ns,
            }))
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_windows_graphics::DevicePolicy;

    #[test]
    fn adapter_type_query_reports_paravirtualized_bit_cleanly() {
        assert!(is_paravirtualized_flags(D3DKMT_ADAPTERTYPE_PARAVIRTUALIZED));
        assert!(!is_paravirtualized_flags(0x3)); // RenderSupported | DisplaySupported

        let device = Device::new(DevicePolicy::HardwareOrWarp).unwrap();
        let dxgi: IDXGIDevice = device.raw().cast().unwrap();
        let flags = query_adapter_type_flags(&dxgi).unwrap();
        // Hardware GPUs report RenderSupported (0x1); display-only VM adapters
        // (e.g. Hyper-V Video paired with WARP) report DisplaySupported (0x2)
        // or SoftwareDevice (0x4) without RenderSupported.
        assert_ne!(
            flags & 0x7,
            0,
            "expected RenderSupported, DisplaySupported, or SoftwareDevice bit in 0x{flags:08x}"
        );
    }

    #[test]
    fn interop_cpp_guard_rejects_null_pointers_with_invalidarg() {
        let mut out = ptr::null_mut();
        // SAFETY: null interop/iid pointers are explicitly checked before dereferencing.
        let win_hr = unsafe {
            anyremote_wgc_create_for_window(
                ptr::null_mut(),
                windows::Win32::Foundation::HWND(ptr::null_mut()),
                &GraphicsCaptureItem::IID,
                &mut out,
            )
        };
        assert_eq!(win_hr, E_INVALIDARG);
        assert!(out.is_null());

        // SAFETY: null interop/iid pointers are explicitly checked before dereferencing.
        let mon_hr = unsafe {
            anyremote_wgc_create_for_monitor(
                ptr::null_mut(),
                windows::Win32::Graphics::Gdi::HMONITOR(ptr::null_mut()),
                &GraphicsCaptureItem::IID,
                &mut out,
            )
        };
        assert_eq!(mon_hr, E_INVALIDARG);
        assert!(out.is_null());
    }

    #[test]
    fn repeated_apartment_cycles_keep_static_winrt_factories_valid() {
        // Reproduces Win10 19044 0xC0000005 crash in GraphicsCaptureSession::IsSupported
        // when the last Apartment drops (RoUninitialize) and a subsequent capture
        // re-enters initialize() on a fresh or reused thread.
        for _ in 0..3 {
            std::thread::spawn(|| {
                let apartment = initialize().expect("RoInitialize MTA");
                let _ = GraphicsCaptureSession::IsSupported().expect("IsSupported");
                drop(apartment);
            })
            .join()
            .unwrap();
        }
    }
}
