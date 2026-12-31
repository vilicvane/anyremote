//! Strict, thread-bound, one-input/one-output H.264 transforms.
mod events;
mod media;

use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_graphics::{Device, Image, PixelFormat};
pub use events::Cancellation;
use events::Events;
pub(crate) use events::Wait;
#[cfg(test)]
pub(crate) use media::nal_types;
pub(crate) use media::scan_nals;
use media::{
    Runtime, bytes, codec_subtype, input_sample, media_type, output_sample, set, stream_ids,
};
use std::{
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex, Weak},
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D},
        Media::MediaFoundation::*,
        System::{Com::*, Variant::VARIANT},
    },
    core::Interface,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Cancelled,
    Deadline,
    Poisoned,
    Protocol(&'static str),
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "video operation cancelled",
            Self::Deadline => "video operation deadline elapsed",
            Self::Poisoned => "video reference chain is poisoned; recreate the codec",
            Self::Protocol(message) => message,
        })
    }
}
impl std::error::Error for Failure {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Software,
    Hardware,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeSelection {
    Software,
    D3d11,
}

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub codec: crate::VideoCodec,
    pub coded_size: [u32; 2],
    pub frame_rate: [u32; 2],
    pub bitrate: u32,
    pub peak_bitrate: Option<u32>,
    pub qp: Option<u8>,
    pub gop: u32,
    pub max_sample_bytes: usize,
    pub max_packet_bytes: usize,
}
fn vbv_buffer_bytes(bitrate: u32, peak_bitrate: Option<u32>) -> u32 {
    // ~133 ms of peak/mean budget (floor 256 KiB): large enough for a crisp
    // high-DPI (2880x1824) dense-text IDR without letting NVENC dump multi-
    // megabyte spikes onto Wi-Fi/Tailscale.
    peak_bitrate
        .unwrap_or(bitrate)
        .saturating_div(60)
        .max(256 * 1024)
}

fn max_qp_for_bitrate(codec: crate::VideoCodec, coded_size: [u32; 2], bitrate: u32) -> u32 {
    let pixels = u64::from(coded_size[0]).saturating_mul(u64::from(coded_size[1]));
    let bps = u64::from(bitrate);
    match codec {
        // Scale H.264 MaxQP with bits-per-pixel headroom: at full uncongested
        // LAN/Wi-Fi bitrates (>= 4 bpp, e.g. 28 Mbps at 2880x1824) cap MaxQP
        // at 36 so starting a scroll after a static page never drops into
        // QP 42–51 CBR panic blur; under congestion / low tiers unlock to 44/51
        // so NVENC strictly obeys CBR without blowing past 15 Mbps or 5G caps.
        crate::VideoCodec::H264 => {
            if bps >= pixels.saturating_mul(4) {
                36
            } else if bps >= pixels.saturating_mul(2) {
                44
            } else {
                51
            }
        }
        // NVIDIA's HEVC MFT collapses initial dense-text IDRs when MaxQP=51;
        // scale the HEVC MaxQP ceiling with bits-per-pixel budget (34..50) so
        // terminal sharpness (>= 30 dB scroll) and congested Wi-Fi scrolling
        // both hold budget.
        crate::VideoCodec::Hevc => {
            if bps >= pixels.saturating_mul(4) {
                34
            } else if bps >= pixels.saturating_mul(2) {
                42
            } else if bps >= pixels {
                46
            } else {
                50
            }
        }
    }
}

fn min_qp_for_bitrate(
    codec: crate::VideoCodec,
    _coded_size: [u32; 2],
    _bitrate: u32,
) -> Option<u32> {
    match codec {
        // Prevent NVENC H.264 from burning the entire 700 KiB VBV buffer at
        // ultra-low QP (<26) on post-idle scroll bursts (450–510 KiB spikes
        // that saturate 15–30 Mbps Wi-Fi), while keeping full VBV headroom
        // for crisp high-DPI IDRs and terminal text.
        crate::VideoCodec::H264 => Some(26),
        crate::VideoCodec::Hevc => None,
    }
}

fn quality_vs_speed_for_codec(codec: crate::VideoCodec) -> u32 {
    match codec {
        // Keep hardware NVENC H.264 in its real-time low-latency preset tier:
        // values >= 66 flip NVIDIA's H.264 MFT into a ~2x-3x slower high-effort
        // pass that exceeds 16.67 ms at 2880x1824 after idle GPU downclocking.
        // HEVC MFT already encodes in ~5 ms at 66 while preserving crisp text.
        crate::VideoCodec::H264 => 33,
        crate::VideoCodec::Hevc => 66,
    }
}

fn nv12_len(size: [u32; 2]) -> Result<usize> {
    ensure!(
        size.iter().all(|value| *value != 0 && value % 2 == 0),
        Failure::Protocol("NV12 dimensions must be positive and even")
    );
    let pixels = u64::from(size[0]) * u64::from(size[1]);
    let bytes = pixels
        .checked_add(pixels / 2)
        .context("NV12 size overflow")?;
    ensure!(
        bytes <= u64::from(u32::MAX),
        Failure::Protocol("NV12 sample exceeds MF's u32 length")
    );
    Ok(bytes as usize)
}
fn validate_limits(
    size: [u32; 2],
    rate: [u32; 2],
    sample_limit: usize,
    packet_limit: usize,
) -> Result<()> {
    ensure!(
        rate.iter().all(|value| *value != 0),
        Failure::Protocol("frame-rate numerator and denominator must be positive")
    );
    ensure!(
        sample_limit <= u32::MAX as usize && packet_limit > 0 && packet_limit <= sample_limit,
        Failure::Protocol("invalid sample or packet allocation limit")
    );
    ensure!(
        nv12_len(size)? <= sample_limit,
        Failure::Protocol("NV12 dimensions exceed the configured allocation limit")
    );
    Ok(())
}

/// Shares a single `IMFDXGIDeviceManager` across all Media Foundation transforms
/// bound to the same `ID3D11Device` so internal MFT worker threads serialize
/// `ID3D11VideoContext` access via the same native `LockDevice` critical section.
struct SharedDxgiManager {
    device_key: usize,
    manager: IMFDXGIDeviceManager,
    _device: Arc<Device>,
}

// SAFETY: `IMFDXGIDeviceManager` is Media Foundation's thread-safe cross-apartment
// D3D11 synchronization manager (`LockDevice` / `OpenDeviceHandle`).
unsafe impl Send for SharedDxgiManager {}
// SAFETY: `IMFDXGIDeviceManager` is thread-safe for concurrent shared references.
unsafe impl Sync for SharedDxgiManager {}

static DXGI_MANAGERS: Mutex<Option<HashMap<usize, Weak<SharedDxgiManager>>>> = Mutex::new(None);

impl SharedDxgiManager {
    fn acquire(device: Arc<Device>) -> Result<Arc<Self>> {
        let device_key = device.raw().as_raw() as usize;
        let mut guard = DXGI_MANAGERS.lock().unwrap_or_else(|e| e.into_inner());
        let registry = guard.get_or_insert_with(HashMap::new);
        if let Some(existing) = registry.get(&device_key).and_then(Weak::upgrade) {
            return Ok(existing);
        }

        // SAFETY: `device.raw()` is a live D3D11 device retained in `_device`.
        let manager = unsafe {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .context("create codec DXGI manager")?;
            let manager = manager.context("missing DXGI device manager")?;
            manager
                .ResetDevice(device.raw(), token)
                .context("associate codec D3D11 device")?;
            manager
        };

        let shared = Arc::new(Self {
            device_key,
            manager,
            _device: device,
        });
        registry.insert(device_key, Arc::downgrade(&shared));
        Ok(shared)
    }

    /// Open a persistent DXGI device handle owned by one codec thread so
    /// per-frame `LockDevice`/`UnlockDevice` avoids repeated `OpenDeviceHandle`
    /// and `CloseDeviceHandle` COM/kernel round-trips.
    fn open_handle(self: &Arc<Self>) -> Result<DxgiDeviceHandle> {
        // SAFETY: `self.manager` is live and associated with `_device`.
        let handle = unsafe { self.manager.OpenDeviceHandle() }
            .context("open DXGI device manager handle")?;
        Ok(DxgiDeviceHandle {
            manager: Arc::clone(self),
            handle,
        })
    }
}

/// Thread-owned persistent handle into [`SharedDxgiManager`].
struct DxgiDeviceHandle {
    manager: Arc<SharedDxgiManager>,
    handle: HANDLE,
}

impl DxgiDeviceHandle {
    /// Serialize D3D11 context work on DXVA/MFT-managed surfaces with Media
    /// Foundation's own `IMFDXGIDeviceManager::LockDevice` critical section.
    /// Always acquires `LockDevice` BEFORE any `ID3D10Multithread` context lock
    /// to match Media Foundation's internal lock order and prevent deadlock.
    fn with_device_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        struct LockGuard<'a> {
            manager: &'a IMFDXGIDeviceManager,
            handle: HANDLE,
        }
        impl Drop for LockGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: balances a successful `LockDevice` on the live manager and handle.
                unsafe {
                    let _ = self.manager.UnlockDevice(self.handle, false);
                }
            }
        }
        let mut raw = std::ptr::null_mut();
        // SAFETY: blocking LockDevice returns an owned ID3D11Device reference in `raw`.
        unsafe {
            self.manager
                .manager
                .LockDevice(self.handle, &ID3D11Device::IID, &mut raw, true)
                .context("lock DXGI device manager")?;
        }
        let _lock = LockGuard {
            manager: &self.manager.manager,
            handle: self.handle,
        };
        let _locked_device = if !raw.is_null() {
            // SAFETY: `LockDevice` transferred one refcount in `raw`; drop it before UnlockDevice.
            Some(unsafe { ID3D11Device::from_raw(raw) })
        } else {
            None
        };
        let outcome = f();
        drop(_locked_device);
        drop(_lock);
        outcome
    }
}

impl Drop for DxgiDeviceHandle {
    fn drop(&mut self) {
        // SAFETY: closes the handle opened by `SharedDxgiManager::open_handle`
        // while `self.manager` is still alive.
        unsafe {
            let _ = self.manager.manager.CloseDeviceHandle(self.handle);
        }
    }
}

impl Drop for SharedDxgiManager {
    fn drop(&mut self) {
        let mut guard = DXGI_MANAGERS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(registry) = guard.as_mut()
            && registry
                .get(&self.device_key)
                .is_some_and(|weak| weak.strong_count() == 0)
        {
            registry.remove(&self.device_key);
        }
    }
}

// COM fields precede Runtime. Drop closes callback access before shutdown; field
// destruction then releases every transform/manager reference before MFShutdown.
struct Core {
    transform: IMFTransform,
    activation: Option<IMFActivate>,
    events: Option<Events>,
    device_handle: Option<DxgiDeviceHandle>,
    manager: Option<Arc<SharedDxgiManager>>,
    device: Option<Arc<Device>>,
    input: u32,
    output: u32,
    _runtime: Rc<Runtime>,
}
impl Core {
    fn new(transform: IMFTransform, activation: Option<IMFActivate>, runtime: Rc<Runtime>) -> Self {
        Self {
            transform,
            activation,
            events: None,
            device_handle: None,
            manager: None,
            device: None,
            input: 0,
            output: 0,
            _runtime: runtime,
        }
    }
    fn configure(&mut self, device: Option<Arc<Device>>) -> Result<bool> {
        // SAFETY: Configuration precedes streaming and has one owning thread.
        let attributes =
            unsafe { self.transform.GetAttributes() }.context("read transform attributes")?;
        // SAFETY: Attribute reads have no borrowed output data.
        let asynchronous = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if asynchronous {
            // SAFETY: Required opt-in before calling an asynchronous transform.
            unsafe {
                attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
        }
        if let Some(device) = device {
            // SAFETY: The shared manager and its D3D device remain retained by this core.
            unsafe {
                ensure!(
                    attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
                    Failure::Protocol("codec does not support D3D11 surfaces")
                );
            }
            let shared = SharedDxgiManager::acquire(device.clone())?;
            let device_handle = shared.open_handle()?;
            // SAFETY: `shared.manager` outlives this transform via `self.manager`.
            unsafe {
                self.transform
                    .ProcessMessage(
                        MFT_MESSAGE_SET_D3D_MANAGER,
                        shared.manager.as_raw() as usize,
                    )
                    .context("set transform D3D manager")?;
            }
            self.device_handle = Some(device_handle);
            self.manager = Some(shared);
            self.device = Some(device);
        }
        (self.input, self.output) =
            stream_ids(&self.transform).context("query codec stream IDs")?;
        Ok(asynchronous)
    }
    fn start(&mut self, asynchronous: bool) -> Result<()> {
        if asynchronous {
            self.events = Some(
                Events::new(&self.transform).context("subscribe to asynchronous codec events")?,
            );
        }
        // SAFETY: Types are negotiated and this core exclusively owns streaming.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("notify codec begin streaming")?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("notify codec start of stream")?;
        }
        Ok(())
    }
    fn input(&mut self, sample: &IMFSample, wait: &Wait<'_>) -> Result<()> {
        wait.check()?;
        if let Some(events) = &mut self.events {
            events.input(wait)?;
        }
        wait.check()?;
        // SAFETY: Sample retains its buffer throughout the synchronous call.
        unsafe {
            self.transform.ProcessInput(self.input, sample, 0)?;
        }
        wait.check()?;
        if let Some(events) = &mut self.events {
            events.output(wait)?;
        }
        wait.check()
    }
}
impl Drop for Core {
    fn drop(&mut self) {
        if let Some(events) = &self.events {
            events.close();
        }
        // SAFETY: Teardown runs on the owner's MTA thread, before any fields or
        // Runtime are released. Async Shutdown breaks the pending callback cycle.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = MFShutdownObject(&self.transform);
            if let Some(activation) = &self.activation {
                let _ = activation.ShutdownObject();
            }
        }
    }
}

pub(crate) struct Encoder {
    core: Core,
    config: Config,
    pub backend: String,
    active_min_qp: Option<u32>,
    active_max_qp: Option<u32>,
    time: Option<i64>,
    poisoned: bool,
}
enum EncoderInput<'a> {
    Nv12(&'a [u8]),
    Image(&'a Image),
}
impl Encoder {
    pub(crate) fn new(
        config: Config,
        selection: Selection,
        device: Option<Arc<Device>>,
    ) -> Result<Self> {
        validate_limits(
            config.coded_size,
            config.frame_rate,
            config.max_sample_bytes,
            config.max_packet_bytes,
        )?;
        ensure!(
            config.bitrate > 0
                && config.qp.is_none_or(|qp| qp <= 51)
                && config
                    .peak_bitrate
                    .is_none_or(|peak| peak >= config.bitrate),
            Failure::Protocol("invalid bitrate, peak bitrate, or H.264 QP")
        );
        ensure!(
            selection == Selection::Hardware || device.is_none(),
            Failure::Protocol("software encoder does not accept D3D11 images")
        );
        ensure!(
            selection == Selection::Hardware || config.codec == crate::VideoCodec::H264,
            Failure::Protocol("software encoder only supports H.264")
        );
        let runtime = Runtime::new()?;
        if selection == Selection::Hardware {
            let mut failures = Vec::new();
            let mut last_error = None;
            for activation in media::activations(device.as_ref(), config.codec)? {
                // SAFETY: Activation occurs inside this owner's initialized MTA.
                let transform = unsafe { activation.ActivateObject::<IMFTransform>() };
                let result = transform
                    .with_context(|| format!("activate hardware {:?} MFT", config.codec))
                    .and_then(|transform| {
                        let core = Core::new(transform, Some(activation.clone()), runtime.clone());
                        Self::configure(core, config.clone(), device.clone())
                    });
                match result {
                    Ok(encoder) => return Ok(encoder),
                    Err(error) => {
                        failures.push(format!("{error:#}"));
                        last_error = Some(error);
                        // SAFETY: Also balances a partially successful ActivateObject.
                        unsafe {
                            let _ = activation.ShutdownObject();
                        }
                    }
                }
            }
            let message = format!(
                "no hardware {:?} encoder accepted this configuration: {}",
                config.codec,
                failures.join("; ")
            );
            return Err(last_error.unwrap_or_else(|| {
                anyhow::anyhow!("no hardware {:?} encoder is installed", config.codec)
            }))
            .context(message);
        }
        // SAFETY: COM and MF are initialized on this MTA thread.
        let transform =
            unsafe { CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::configure(Core::new(transform, None, runtime), config, None)
    }
    fn configure(mut core: Core, config: Config, device: Option<Arc<Device>>) -> Result<Self> {
        let asynchronous = core.configure(device)?;
        let transform = &core.transform;
        set(transform, &CODECAPI_AVLowLatencyMode, VARIANT::from(true))
            .context("enable low latency")?;
        let mut active_min_qp = None;
        let mut active_max_qp = None;
        if let Some(qp) = config.qp {
            set(
                transform,
                &CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32),
            )?;
            set(
                transform,
                &CODECAPI_AVEncCommonMeanBitRate,
                VARIANT::from(config.bitrate),
            )?;
            set(
                transform,
                &CODECAPI_AVEncVideoEncodeQP,
                VARIANT::from(u64::from(qp)),
            )?;
        } else {
            // Hardware NVIDIA MFTs (both H.264 and HEVC) honor live
            // `ICodecAPI::SetValue(MeanBitRate)` reliably in CBR mode (and HEVC
            // MFT avoids PeakConstrainedVBR's broken 29 dB intra clamp), while
            // software MFTs still benefit from PeakConstrainedVBR.
            let vbr_configured = core.activation.is_none()
                && config.peak_bitrate.is_some_and(|peak| {
                    set(
                        transform,
                        &CODECAPI_AVEncCommonRateControlMode,
                        VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
                    )
                    .is_ok()
                        && set(
                            transform,
                            &CODECAPI_AVEncCommonMeanBitRate,
                            VARIANT::from(config.bitrate),
                        )
                        .is_ok()
                        && set(
                            transform,
                            &CODECAPI_AVEncCommonMaxBitRate,
                            VARIANT::from(peak),
                        )
                        .is_ok()
                });
            if !vbr_configured {
                set(
                    transform,
                    &CODECAPI_AVEncCommonRateControlMode,
                    VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                )?;
                set(
                    transform,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    VARIANT::from(config.bitrate),
                )?;
            }
            // Keep VBV bounded (~133 ms, floor 256 KiB) and apply codec-specific
            // QP bounds (H.264: unlocked MaxQP=51 + MinQP=26 for CBR/burst control;
            // HEVC: bitrate-scaled MaxQP=34..50 for crisp high-DPI text IDRs).
            let buffer_bytes = vbv_buffer_bytes(config.bitrate, config.peak_bitrate);
            let _ = set(
                transform,
                &CODECAPI_AVEncCommonBufferSize,
                VARIANT::from(buffer_bytes),
            );
            let initial_max_qp =
                max_qp_for_bitrate(config.codec, config.coded_size, config.bitrate);
            let _ = set(
                transform,
                &CODECAPI_AVEncVideoMaxQP,
                VARIANT::from(initial_max_qp),
            );
            active_max_qp = Some(initial_max_qp);
            if let Some(min_qp) =
                min_qp_for_bitrate(config.codec, config.coded_size, config.bitrate)
            {
                let _ = set(transform, &CODECAPI_AVEncVideoMinQP, VARIANT::from(min_qp));
                active_min_qp = Some(min_qp);
            }
        }
        let _ = set(
            transform,
            &CODECAPI_AVEncCommonQualityVsSpeed,
            VARIANT::from(quality_vs_speed_for_codec(config.codec)),
        );
        set(
            transform,
            &CODECAPI_AVEncMPVGOPSize,
            VARIANT::from(config.gop),
        )?;
        // Explicit zero B-frames keeps low-latency 1-in/1-out ordering even on Main/High profiles.
        let _ = set(
            transform,
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            VARIANT::from(0u32),
        );
        let input = media_type(&MFVideoFormat_NV12, config.coded_size, config.frame_rate)?;
        match config.codec {
            crate::VideoCodec::H264 => {
                // Prefer High (CABAC + 8x8 transforms) then Main, falling back to Base
                // if an MFT rejects higher profiles. B-frames remain disabled above.
                let mut last_output_error = None;
                for profile in [
                    eAVEncH264VProfile_High,
                    eAVEncH264VProfile_Main,
                    eAVEncH264VProfile_Base,
                ] {
                    let output =
                        media_type(&MFVideoFormat_H264, config.coded_size, config.frame_rate)?;
                    // SAFETY: Media types and all attributes stay alive until SetOutputType returns.
                    let attempt = unsafe {
                        output.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)?;
                        output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
                        transform.SetOutputType(core.output, &output, 0)
                    };
                    match attempt {
                        Ok(()) => {
                            last_output_error = None;
                            break;
                        }
                        Err(error) => {
                            last_output_error = Some(error);
                        }
                    }
                }
                if let Some(error) = last_output_error {
                    return Err(error).context("set H.264 output type");
                }
            }
            crate::VideoCodec::Hevc => {
                // Prefer explicit 8-bit 4:2:0 Main profile, falling back to
                // driver-default Main profile if an MFT rejects the profile tag.
                let mut last_output_error = None;
                for profile in [Some(eAVEncH265VProfile_Main_420_8.0 as u32), None] {
                    let output =
                        media_type(&MFVideoFormat_HEVC, config.coded_size, config.frame_rate)?;
                    // SAFETY: Media types and all attributes stay alive until SetOutputType returns.
                    let attempt = unsafe {
                        output.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)?;
                        if let Some(profile) = profile {
                            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                        }
                        transform.SetOutputType(core.output, &output, 0)
                    };
                    match attempt {
                        Ok(()) => {
                            last_output_error = None;
                            break;
                        }
                        Err(error) => {
                            last_output_error = Some(error);
                        }
                    }
                }
                if let Some(error) = last_output_error {
                    return Err(error).context("set HEVC output type");
                }
            }
        }
        // SAFETY: Input media type and attributes stay alive until SetInputType returns.
        unsafe {
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, config.coded_size[0])?;
            input.SetUINT32(&MF_MT_SAMPLE_SIZE, nv12_len(config.coded_size)? as u32)?;
            transform
                .SetInputType(core.input, &input, 0)
                .context("set NV12 input type")?;
        }
        let backend = if let Some(activation) = &core.activation {
            // SAFETY: String storage is sized from the activation's reported length.
            unsafe {
                let count = activation.GetStringLength(&MFT_FRIENDLY_NAME_Attribute)?;
                let mut name = vec![
                    0u16;
                    usize::try_from(count)?
                        .checked_add(1)
                        .context("codec name length overflow")?
                ];
                activation.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None)?;
                format!(
                    "hardware: {}",
                    String::from_utf16_lossy(&name[..count as usize])
                )
            }
        } else {
            "software: Microsoft H.264".into()
        };
        core.start(asynchronous)?;
        Ok(Self {
            core,
            config,
            backend,
            active_min_qp,
            active_max_qp,
            time: None,
            poisoned: false,
        })
    }
    pub(crate) fn set_bitrate(&mut self, bitrate: u32, peak_bitrate: Option<u32>) -> Result<()> {
        ensure!(!self.poisoned, Failure::Poisoned);
        ensure!(
            bitrate > 0 && peak_bitrate.is_none_or(|peak| peak >= bitrate),
            Failure::Protocol("invalid bitrate or peak bitrate")
        );
        if self.config.bitrate == bitrate && self.config.peak_bitrate == peak_bitrate {
            return Ok(());
        }
        set(
            &self.core.transform,
            &CODECAPI_AVEncCommonMeanBitRate,
            VARIANT::from(bitrate),
        )
        .context("update H.264 mean bitrate")?;
        if let Some(peak) = peak_bitrate {
            let _ = set(
                &self.core.transform,
                &CODECAPI_AVEncCommonMaxBitRate,
                VARIANT::from(peak),
            );
        }
        let _ = set(
            &self.core.transform,
            &CODECAPI_AVEncCommonBufferSize,
            VARIANT::from(vbv_buffer_bytes(bitrate, peak_bitrate)),
        );
        let next_max_qp = max_qp_for_bitrate(self.config.codec, self.config.coded_size, bitrate);
        let next_min_qp = min_qp_for_bitrate(self.config.codec, self.config.coded_size, bitrate)
            .map(|qp| qp.min(next_max_qp));
        self.apply_qp_bounds(next_min_qp, next_max_qp);
        self.config.bitrate = bitrate;
        self.config.peak_bitrate = peak_bitrate;
        Ok(())
    }
    fn apply_qp_bounds(&mut self, target_min_qp: Option<u32>, target_max_qp: u32) {
        let desired_min = target_min_qp.unwrap_or(0).min(target_max_qp);
        let current_min = self.active_min_qp.unwrap_or(0);
        let current_max = self.active_max_qp.unwrap_or(51);

        // Preserve `MinQP <= MaxQP` across every `ICodecAPI::SetValue` call so
        // hardware MFTs never silently reject or clamp a lowered static `MaxQP`
        // (e.g., H.264 default `MinQP=26` blocking `MaxQP=20` during settle).
        if desired_min < current_min
            && set(
                &self.core.transform,
                &CODECAPI_AVEncVideoMinQP,
                VARIANT::from(desired_min),
            )
            .is_ok()
        {
            self.active_min_qp = Some(desired_min);
        }
        if (target_max_qp != current_max || self.active_max_qp.is_none())
            && set(
                &self.core.transform,
                &CODECAPI_AVEncVideoMaxQP,
                VARIANT::from(target_max_qp),
            )
            .is_ok()
        {
            self.active_max_qp = Some(target_max_qp);
        }
        if (desired_min > self.active_min_qp.unwrap_or(0)
            || (target_min_qp.is_some() && self.active_min_qp.is_none()))
            && set(
                &self.core.transform,
                &CODECAPI_AVEncVideoMinQP,
                VARIANT::from(desired_min),
            )
            .is_ok()
        {
            self.active_min_qp = Some(desired_min);
        }
    }
    pub(crate) fn set_max_qp(&mut self, max_qp: Option<u32>) -> Result<()> {
        ensure!(!self.poisoned, Failure::Poisoned);
        let (target_min, target_max) = match max_qp {
            Some(v) => {
                let cap = v.clamp(12, 51);
                let floor = min_qp_for_bitrate(
                    self.config.codec,
                    self.config.coded_size,
                    self.config.bitrate,
                )
                .map(|base| base.min(cap.min(12)));
                (floor, cap)
            }
            None => {
                let default_max = max_qp_for_bitrate(
                    self.config.codec,
                    self.config.coded_size,
                    self.config.bitrate,
                );
                let default_min = min_qp_for_bitrate(
                    self.config.codec,
                    self.config.coded_size,
                    self.config.bitrate,
                )
                .map(|qp| qp.min(default_max));
                (default_min, default_max)
            }
        };
        self.apply_qp_bounds(target_min, target_max);
        Ok(())
    }
    pub(crate) fn encode_nv12(
        &mut self,
        data: &[u8],
        time: i64,
        duration: i64,
        force_idr: bool,
        wait: &Wait<'_>,
    ) -> Result<(Vec<u8>, bool)> {
        self.encode(EncoderInput::Nv12(data), time, duration, force_idr, wait)
    }
    pub(crate) fn encode_image(
        &mut self,
        image: &Image,
        time: i64,
        duration: i64,
        force_idr: bool,
        wait: &Wait<'_>,
    ) -> Result<(Vec<u8>, bool)> {
        self.encode(EncoderInput::Image(image), time, duration, force_idr, wait)
    }
    fn encode(
        &mut self,
        input: EncoderInput<'_>,
        time: i64,
        duration: i64,
        force_idr: bool,
        wait: &Wait<'_>,
    ) -> Result<(Vec<u8>, bool)> {
        ensure!(!self.poisoned, Failure::Poisoned);
        self.poisoned = true;
        let value = self.encode_inner(input, time, duration, force_idr, wait)?;
        self.time = Some(time);
        self.poisoned = false;
        Ok(value)
    }
    fn encode_inner(
        &mut self,
        input: EncoderInput<'_>,
        time: i64,
        duration: i64,
        force_idr: bool,
        wait: &Wait<'_>,
    ) -> Result<(Vec<u8>, bool)> {
        wait.check()?;
        check_time(self.time, time, duration)?;
        let length = nv12_len(self.config.coded_size)?;
        let sample = match input {
            EncoderInput::Image(image) => {
                ensure!(
                    self.core
                        .device
                        .as_ref()
                        .is_some_and(|device| device.raw() == image.device().raw())
                        && image.size() == self.config.coded_size
                        && image.origin() == [0, 0]
                        && image.format() == PixelFormat::Nv12,
                    Failure::Protocol("GPU encoder input device, size, origin or format mismatch")
                );
                // Flush pending 3D NV12 conversion draws on the D3D11 immediate
                // context before handing the texture to an async hardware MFT /
                // NVENC queue so the encoder never samples unrendered zeroed VRAM.
                image.device().flush();
                // SAFETY: The image and sample retain the same live D3D resource.
                unsafe {
                    let buffer = MFCreateDXGISurfaceBuffer(
                        &ID3D11Texture2D::IID,
                        image.texture(),
                        image.subresource(),
                        false,
                    )?;
                    buffer.SetCurrentLength(length as u32)?;
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&buffer)?;
                    sample.SetSampleTime(time)?;
                    sample.SetSampleDuration(duration)?;
                    sample
                }
            }
            EncoderInput::Nv12(data) => {
                ensure!(
                    data.len() == length,
                    Failure::Protocol("NV12 input length mismatch")
                );
                input_sample(
                    &self.core.transform,
                    self.core.input,
                    data,
                    time,
                    duration,
                    self.config.max_sample_bytes,
                    false,
                )?
            }
        };
        let force_idr = force_idr || self.time.is_none();
        if force_idr {
            // SAFETY: Attributes apply only to this live input sample.
            unsafe {
                sample.SetUINT32(
                    &MFSampleExtension_Discontinuity,
                    u32::from(self.time.is_none()),
                )?;
            }
            set(
                &self.core.transform,
                &CODECAPI_AVEncVideoForceKeyFrame,
                // CODECAPI specifies ULONG (VT_UI4), unlike AVLowLatencyMode.
                VARIANT::from(1u32),
            )
            .context("request H.264 IDR")?;
        }
        self.core
            .input(&sample, wait)
            .context("H.264 encoder input/event")?;
        let mut output = None;
        for _ in 0..4 {
            wait.check()?;
            match output_sample(
                &self.core.transform,
                self.core.output,
                self.config.max_sample_bytes,
            ) {
                Ok(sample) => {
                    output = sample;
                    break;
                }
                Err(error)
                    if error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|e| e.code() == MF_E_TRANSFORM_STREAM_CHANGE) =>
                {
                    select_compressed(
                        &self.core.transform,
                        self.core.output,
                        codec_subtype(self.config.codec),
                    )?;
                    if let Some(events) = &mut self.core.events {
                        events.output(wait)?;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let output =
            output.context(Failure::Protocol("encoder produced no frame for its input"))?;
        // SAFETY: Sample timestamp is a copied scalar; exact identity is required.
        let output_time = unsafe { output.GetSampleTime()? };
        ensure!(
            output_time == time,
            Failure::Protocol("encoder reordered or changed a timestamp")
        );
        let mut encoded = bytes(&output, self.config.max_packet_bytes)?;
        let summary = scan_nals(self.config.codec, &encoded)?;
        let is_idr = summary.is_keyframe;
        ensure!(
            summary.has_picture,
            Failure::Protocol("encoder produced no compressed picture NAL")
        );
        if force_idr {
            ensure!(
                is_idr,
                Failure::Protocol("encoder did not honor keyframe request")
            );
        }
        // Every random-access point can initialize a new decoder, including
        // naturally scheduled GOP keyframes, not only explicitly requested ones.
        if is_idr {
            if !summary.has_recovery_headers {
                // SAFETY: Read-only blob query, with exact checked output allocation.
                unsafe {
                    let output_type = self.core.transform.GetOutputCurrentType(self.core.output)?;
                    let length = output_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize;
                    ensure!(
                        length > 0
                            && length <= self.config.max_packet_bytes.saturating_sub(encoded.len()),
                        Failure::Protocol("sequence header exceeds packet limit")
                    );
                    let mut header = vec![0; length];
                    output_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                    header.extend(encoded);
                    encoded = header;
                }
            }
            let verified = scan_nals(self.config.codec, &encoded)?;
            ensure!(
                verified.is_keyframe && verified.has_recovery_headers,
                Failure::Protocol("keyframe access unit requires Annex B recovery headers")
            );
        }
        ensure!(
            !encoded.is_empty(),
            Failure::Protocol("empty compressed access unit")
        );
        wait.check()?;
        Ok((encoded, is_idr))
    }
}

/// Bounded grace wait when a synchronous D3D11/DXVA decoder MFT returns
/// `MF_E_TRANSFORM_NEED_MORE_INPUT` while retaining the tracked compressed
/// input sample (~1 VBlank). Event-driven wake returns in 1-3 ms if an internal
/// worker finishes and releases the sample, while genuinely parked inputs fail
/// fast instead of stalling for the caller's full 2 s frame deadline.
const D3D11_INPUT_RELEASE_GRACE: std::time::Duration = std::time::Duration::from_millis(20);
/// Wider grace for synchronous software MFTs whose internal CPU worker threads
/// can be preempted under heavy core contention.
const SOFTWARE_INPUT_RELEASE_GRACE: std::time::Duration = std::time::Duration::from_millis(150);

pub(crate) struct Decoder {
    core: Core,
    codec: crate::VideoCodec,
    size: [u32; 2],
    output_size: [u32; 2],
    max_sample_bytes: usize,
    max_packet_bytes: usize,
    pub backend: String,
    time: Option<i64>,
    poisoned: bool,
}
impl Decoder {
    pub(crate) fn new(
        codec: crate::VideoCodec,
        size: [u32; 2],
        rate: [u32; 2],
        selection: DecodeSelection,
        device: Option<Arc<Device>>,
        max_sample_bytes: usize,
        max_packet_bytes: usize,
    ) -> Result<Self> {
        validate_limits(size, rate, max_sample_bytes, max_packet_bytes)?;
        ensure!(
            (selection == DecodeSelection::D3d11) == device.is_some(),
            Failure::Protocol(
                "D3D11 decoder requires a device; software decoder must not receive one"
            )
        );
        let runtime = Runtime::new()?;
        match codec {
            crate::VideoCodec::H264 => {
                // SAFETY: COM and MF are initialized on this MTA thread.
                let transform =
                    unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)? };
                let core = Core::new(transform, None, runtime);
                Self::configure(
                    core,
                    codec,
                    size,
                    rate,
                    selection,
                    device,
                    max_sample_bytes,
                    max_packet_bytes,
                )
            }
            crate::VideoCodec::Hevc => {
                let mut failures = Vec::new();
                let mut last_error = None;
                for activation in media::decoder_activations(device.as_ref(), codec)? {
                    // SAFETY: Activation occurs inside this owner's initialized MTA.
                    let transform = unsafe { activation.ActivateObject::<IMFTransform>() };
                    let result =
                        transform
                            .context("activate HEVC decoder MFT")
                            .and_then(|transform| {
                                let core =
                                    Core::new(transform, Some(activation.clone()), runtime.clone());
                                Self::configure(
                                    core,
                                    codec,
                                    size,
                                    rate,
                                    selection,
                                    device.clone(),
                                    max_sample_bytes,
                                    max_packet_bytes,
                                )
                            });
                    match result {
                        Ok(decoder) => return Ok(decoder),
                        Err(error) => {
                            failures.push(format!("{error:#}"));
                            last_error = Some(error);
                            // SAFETY: Balances a partially successful ActivateObject.
                            unsafe {
                                let _ = activation.ShutdownObject();
                            }
                        }
                    }
                }
                let message = format!(
                    "no HEVC decoder accepted this configuration: {}",
                    failures.join("; ")
                );
                Err(last_error
                    .unwrap_or_else(|| anyhow::anyhow!("no HEVC decoder MFT is installed")))
                .context(message)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn configure(
        mut core: Core,
        codec: crate::VideoCodec,
        size: [u32; 2],
        rate: [u32; 2],
        selection: DecodeSelection,
        device: Option<Arc<Device>>,
        max_sample_bytes: usize,
        max_packet_bytes: usize,
    ) -> Result<Self> {
        let asynchronous = core.configure(device)?;
        // SAFETY: Decoder attributes are set before type negotiation and streaming.
        unsafe {
            let attributes = core.transform.GetAttributes()?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            let _ = attributes.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            // Microsoft's H.264 decoder MFT specifies VT_UI4 (ULONG) for
            // CODECAPI_AVLowLatencyMode via ICodecAPI; fall back to VT_BOOL for
            // MFTs that accept the boolean variant form.
            if set(
                &core.transform,
                &CODECAPI_AVLowLatencyMode,
                VARIANT::from(1u32),
            )
            .is_err()
            {
                let _ = set(
                    &core.transform,
                    &CODECAPI_AVLowLatencyMode,
                    VARIANT::from(true),
                );
            }
            if codec == crate::VideoCodec::H264 {
                attributes.SetUINT32(
                    &CODECAPI_AVDecVideoAcceleration_H264,
                    u32::from(selection == DecodeSelection::D3d11),
                )?;
            }
            let _ = attributes.SetUINT32(&CODECAPI_AVDecVideoMaxCodedWidth, size[0]);
            let _ = attributes.SetUINT32(&CODECAPI_AVDecVideoMaxCodedHeight, size[1]);
            core.transform.SetInputType(
                core.input,
                &media_type(codec_subtype(codec), size, rate)?,
                0,
            )?;
        }
        let output_size = select_nv12(&core.transform, core.output, codec, size)?;
        core.start(asynchronous)?;
        let codec_label = match codec {
            crate::VideoCodec::H264 => "H.264",
            crate::VideoCodec::Hevc => "HEVC",
        };
        Ok(Self {
            core,
            codec,
            size,
            output_size,
            max_sample_bytes,
            max_packet_bytes,
            backend: if selection == DecodeSelection::D3d11 {
                format!("d3d11({codec_label}): acceleration requested; surface not yet confirmed")
            } else {
                format!("software({codec_label})")
            },
            time: None,
            poisoned: false,
        })
    }
    pub(crate) fn decode_nv12(
        &mut self,
        encoded: &[u8],
        time: i64,
        duration: i64,
        wait: &Wait<'_>,
    ) -> Result<Vec<u8>> {
        ensure!(!self.poisoned, Failure::Poisoned);
        self.poisoned = true;
        let sample = self.decode(encoded, time, duration, wait)?;
        let value = self.read_nv12(&sample)?;
        wait.check()?;
        self.time = Some(time);
        self.poisoned = false;
        Ok(value)
    }
    pub(crate) fn decode_image(
        &mut self,
        encoded: &[u8],
        time: i64,
        duration: i64,
        wait: &Wait<'_>,
    ) -> Result<Image> {
        ensure!(!self.poisoned, Failure::Poisoned);
        self.poisoned = true;
        let sample = self.decode(encoded, time, duration, wait)?;
        let device = self.core.device.clone().context(Failure::Protocol(
            "software decoder has no D3D11 image output",
        ))?;
        // SAFETY: Retain the sample/buffer until its texture has been independently copied.
        let buffer = unsafe { sample.GetBufferByIndex(0)? };
        let dxgi: IMFDXGIBuffer = buffer
            .cast()
            .context("decoder did not produce a DXGI surface")?;
        let mut raw = std::ptr::null_mut();
        // SAFETY: GetResource returns one owned texture reference through this pointer.
        unsafe {
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
        }
        ensure!(
            !raw.is_null(),
            Failure::Protocol("decoder returned a null texture")
        );
        // SAFETY: The successful GetResource transferred an ID3D11Texture2D reference.
        let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
        // SAFETY: Read-only scalar query on the buffer retained above.
        let subresource = unsafe { dxgi.GetSubresourceIndex()? };
        // Lock the shared DXGI device manager and flush the GPU copy BEFORE
        // releasing `sample` back to the DXVA decoder pool so concurrent video
        // decode engines cannot recycle or overwrite this slice mid-copy.
        let copy_and_flush = || -> Result<Image> {
            let image = Image::copy_from(device.clone(), &texture, subresource, self.size)?;
            device.flush();
            Ok(image)
        };
        let image = if let Some(handle) = &self.core.device_handle {
            handle.with_device_lock(copy_and_flush)?
        } else {
            copy_and_flush()?
        };
        ensure!(
            image.format() == PixelFormat::Nv12,
            Failure::Protocol("decoder output texture is not NV12")
        );
        let codec_label = match self.codec {
            crate::VideoCodec::H264 => "H.264",
            crate::VideoCodec::Hevc => "HEVC",
        };
        self.backend = format!("d3d11({codec_label}): owned NV12 surface; acceleration requested");
        wait.check()?;
        self.time = Some(time);
        self.poisoned = false;
        Ok(image)
    }
    /// Advances the H.264 DPB reference state without copying, flushing, or
    /// reading back the decoded output surface (used for superseded intermediate
    /// frames in a decode burst).
    pub(crate) fn decode_discard(
        &mut self,
        encoded: &[u8],
        time: i64,
        duration: i64,
        wait: &Wait<'_>,
    ) -> Result<()> {
        ensure!(!self.poisoned, Failure::Poisoned);
        self.poisoned = true;
        let sample = self.decode(encoded, time, duration, wait)?;
        drop(sample);
        wait.check()?;
        self.time = Some(time);
        self.poisoned = false;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn poison_for_test(&mut self) {
        self.poisoned = true;
    }
    fn decode(
        &mut self,
        encoded: &[u8],
        time: i64,
        duration: i64,
        wait: &Wait<'_>,
    ) -> Result<IMFSample> {
        wait.check()?;
        check_time(self.time, time, duration)?;
        ensure!(
            !encoded.is_empty() && encoded.len() <= self.max_packet_bytes,
            Failure::Protocol("invalid compressed packet length")
        );
        let summary = scan_nals(self.codec, encoded)?;
        let is_idr = summary.is_keyframe;
        let is_first = self.time.is_none();
        if is_first {
            ensure!(
                is_idr && summary.has_recovery_headers,
                Failure::Protocol("new decoder requires an Annex B keyframe with recovery headers")
            );
        }
        // Synchronous MFTs (including hardware DXVA MFTs on first IDR and the
        // software H.264 MFT) may release a retained compressed sample shortly
        // after returning NEED_MORE_INPUT. Tracking release gives one clean
        // bounded wake before declaring failure.
        let track_release = self.core.events.is_none();
        let input = input_sample(
            &self.core.transform,
            self.core.input,
            encoded,
            time,
            duration,
            self.max_sample_bytes,
            track_release,
        )?;
        // SAFETY: Attributes apply only to this newly created input sample.
        unsafe {
            if is_idr {
                let _ = input.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            }
            if is_first {
                let _ = input.SetUINT32(&MFSampleExtension_Discontinuity, 1);
            }
        }
        self.core
            .input(&input, wait)
            .context("H.264 decoder input/event")?;
        let mut input = Some(input);
        let mut metadata = None;
        for output_attempt in 0..4 {
            wait.check()?;
            let mut outcome = output_sample(
                &self.core.transform,
                self.core.output,
                self.max_sample_bytes,
            );
            if track_release
                && input.is_some()
                && outcome.as_ref().err().is_some_and(|error| {
                    error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|error| error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT)
                })
            {
                let input = input.take().unwrap();
                metadata = Some(input_metadata(&input));
                let grace = if self.core.device.is_some() {
                    D3D11_INPUT_RELEASE_GRACE
                } else {
                    SOFTWARE_INPUT_RELEASE_GRACE
                };
                // One ownership wake permits one new output observation. It
                // consumes neither another input nor a format-change retry.
                match wait_input_release(input, wait, grace, outcome.unwrap_err())? {
                    None => {
                        outcome = output_sample(
                            &self.core.transform,
                            self.core.output,
                            self.max_sample_bytes,
                        );
                    }
                    Some(original) => {
                        // Grace elapsed while outer wait is still live: the MFT
                        // parked the input waiting for more samples rather than
                        // finishing an async release. Preserve the native
                        // NEED_MORE_INPUT error so the caller recovers fast.
                        outcome = Err(original);
                    }
                }
            }
            match outcome {
                Ok(Some(output)) => {
                    // SAFETY: Output/type are retained during scalar metadata queries.
                    unsafe {
                        ensure!(
                            output.GetSampleTime()? == time,
                            Failure::Protocol("decoder reordered or changed a timestamp")
                        );
                        let media_type =
                            self.core.transform.GetOutputCurrentType(self.core.output)?;
                        ensure!(
                            media_type.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12,
                            Failure::Protocol("decoder changed output format")
                        );
                        let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
                        let actual = [(size >> 32) as u32, size as u32];
                        ensure!(
                            output_dimensions_compatible(self.codec, self.size, actual),
                            Failure::Protocol("decoder changed coded dimensions")
                        );
                        self.output_size = actual;
                        if self.core.device.is_some() {
                            let buffer = output.GetBufferByIndex(0)?;
                            let _: IMFDXGIBuffer = buffer
                                .cast()
                                .context("D3D11 decoder returned a CPU buffer")?;
                            let codec_label = match self.codec {
                                crate::VideoCodec::H264 => "H.264",
                                crate::VideoCodec::Hevc => "HEVC",
                            };
                            self.backend = format!(
                                "d3d11({codec_label}): NV12 surface; acceleration requested"
                            );
                        }
                    }
                    return Ok(output);
                }
                Err(error)
                    if error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|error| error.code() == MF_E_TRANSFORM_STREAM_CHANGE) =>
                {
                    self.output_size = select_nv12(
                        &self.core.transform,
                        self.core.output,
                        self.codec,
                        self.size,
                    )?
                }
                Err(error) => {
                    let metadata = metadata.get_or_insert_with(|| {
                        input_metadata(input.as_ref().expect("input metadata before release"))
                    });
                    return Err(decoder_output_error(error)).with_context(|| {
                        format!(
                            "low-latency decoder must produce one frame per input: \
                             output_attempt={output_attempt} first_input={} time={time} \
                             duration={duration} {metadata}",
                            self.time.is_none(),
                        )
                    });
                }
                Ok(None) => bail!(Failure::Protocol("decoder produced no frame for its input")),
            }
        }
        bail!(Failure::Protocol(
            "too many decoder format changes for one frame"
        ))
    }
    fn read_nv12(&self, sample: &IMFSample) -> Result<Vec<u8>> {
        // SAFETY: Check before the conversion may allocate a joined buffer.
        let sample_length = unsafe { sample.GetTotalLength()? } as usize;
        ensure!(
            sample_length <= self.max_sample_bytes,
            Failure::Protocol("decoded sample exceeds allocation limit")
        );
        // SAFETY: Both sample and type remain live throughout the copied readback.
        let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
        let length = nv12_len(self.size)?;
        if self.output_size == self.size
            && let Ok(two) = buffer.cast::<IMF2DBuffer>()
        {
            // SAFETY: The contiguous destination is exactly the queried packed NV12 size.
            unsafe {
                ensure!(
                    two.GetContiguousLength()? as usize == length,
                    Failure::Protocol("unexpected contiguous NV12 layout")
                );
                let mut result = vec![0; length];
                two.ContiguousCopyTo(&mut result)?;
                return Ok(result);
            }
        }
        let data = bytes(sample, self.max_sample_bytes)?;
        // SAFETY: Read-only metadata on the negotiated current output type.
        let stride = unsafe {
            self.core
                .transform
                .GetOutputCurrentType(self.core.output)?
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
        }
        .unwrap_or(self.output_size[0]);
        let [width, height] = self.size.map(|value| value as usize);
        let [output_width, output_height] = self.output_size.map(|value| value as usize);
        let stride = stride as usize;
        let output_rows = output_height
            .checked_add(output_height / 2)
            .context("NV12 row count overflow")?;
        let required = stride
            .checked_mul(output_rows)
            .context("NV12 stride overflow")?;
        ensure!(
            stride >= output_width && required <= data.len(),
            Failure::Protocol("invalid NV12 buffer stride")
        );
        let mut packed = Vec::with_capacity(length);
        for row in 0..height {
            packed.extend_from_slice(&data[row * stride..row * stride + width]);
        }
        for row in 0..(height / 2) {
            let src_row = output_height + row;
            packed.extend_from_slice(&data[src_row * stride..src_row * stride + width]);
        }
        Ok(packed)
    }
}
fn input_metadata(input: &IMFSample) -> String {
    // SAFETY: The retained input's scalar attributes are captured only on an
    // error, before releasing its final caller reference.
    unsafe {
        format!(
            "clean_point={:?} discontinuity={:?}",
            input.GetUINT32(&MFSampleExtension_CleanPoint),
            input.GetUINT32(&MFSampleExtension_Discontinuity),
        )
    }
}

fn wait_input_release(
    input: IMFSample,
    wait: &Wait<'_>,
    grace: std::time::Duration,
    original: anyhow::Error,
) -> Result<Option<anyhow::Error>> {
    let bounded = Wait {
        deadline: wait.deadline.min(std::time::Instant::now() + grace),
        cancellation: wait.cancellation,
    };
    match events::SampleRelease::new(input).and_then(|released| released.wait(&bounded)) {
        Ok(()) => Ok(None),
        Err(error) => {
            if error.downcast_ref::<Failure>() == Some(&Failure::Deadline) {
                match wait.check() {
                    Ok(()) => return Ok(Some(original)),
                    Err(outer) => {
                        if let Some(failure) = outer.downcast_ref::<Failure>() {
                            return Err(original.context(*failure));
                        }
                    }
                }
            }
            // Keep both the original native cause and the typed cancellation/deadline.
            // A notification failure never turns into a successful decode or replay.
            if let Some(failure) = error.downcast_ref::<Failure>() {
                Err(original.context(*failure))
            } else {
                Err(original.context(format!("wait for compressed input release: {error:#}")))
            }
        }
    }
}

fn decoder_output_error(error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|error| error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT)
    {
        // This decoder requires one output for each complete access unit. An
        // MFT may report this instead of a format change for mismatched input,
        // but the HRESULT alone does not prove a particular bitstream defect.
        error.context(Failure::Protocol(
            "decoder needs more input after a complete access unit",
        ))
    } else {
        error
    }
}
fn check_time(previous: Option<i64>, time: i64, duration: i64) -> Result<()> {
    ensure!(
        time >= 0
            && duration > 0
            && time.checked_add(duration).is_some()
            && previous.is_none_or(|previous| time > previous),
        Failure::Protocol(
            "timestamps must be nonnegative, increasing, and have a positive nonoverflowing duration"
        )
    );
    Ok(())
}
fn output_dimensions_compatible(
    codec: crate::VideoCodec,
    expected: [u32; 2],
    actual: [u32; 2],
) -> bool {
    match codec {
        crate::VideoCodec::H264 => actual == expected,
        // Hardware HEVC encoders commonly pad SPS `pic_width/height_in_luma_samples`
        // up to a 32- or 64-pixel CTU boundary while retaining the requested
        // conformance window; the decoder emits the CTU-aligned NV12 surface and
        // `Image::copy_from` exposes the exact top-left `expected` region.
        crate::VideoCodec::Hevc => {
            actual[0] >= expected[0]
                && actual[1] >= expected[1]
                && actual[0] - expected[0] < 64
                && actual[1] - expected[1] < 64
                && actual[0].is_multiple_of(2)
                && actual[1].is_multiple_of(2)
        }
    }
}

fn select_nv12(
    transform: &IMFTransform,
    id: u32,
    codec: crate::VideoCodec,
    size: [u32; 2],
) -> Result<[u32; 2]> {
    // A malformed transform cannot hold initialization forever by enumerating
    // unlimited types; Windows' H.264/HEVC decoders expose only a few pixel formats.
    for index in 0..64 {
        // SAFETY: Read-only enumeration of a live transform's output type.
        let media_type = unsafe { transform.GetOutputAvailableType(id, index)? };
        // SAFETY: Scalar attributes read from this retained media type.
        unsafe {
            if media_type.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                let dimensions = media_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let actual = [(dimensions >> 32) as u32, dimensions as u32];
                ensure!(
                    output_dimensions_compatible(codec, size, actual),
                    Failure::Protocol("decoder negotiated unexpected dimensions")
                );
                transform.SetOutputType(id, &media_type, 0)?;
                return Ok(actual);
            }
        }
    }
    bail!(Failure::Protocol("decoder offers no NV12 output"))
}

fn select_compressed(
    transform: &IMFTransform,
    id: u32,
    subtype: &windows::core::GUID,
) -> Result<()> {
    for index in 0..64 {
        // SAFETY: Read-only enumeration of a live transform's available compressed output type.
        let media_type = unsafe { transform.GetOutputAvailableType(id, index)? };
        // SAFETY: Scalar GUID query and synchronous output type selection.
        unsafe {
            if media_type.GetGUID(&MF_MT_SUBTYPE)? == *subtype {
                transform.SetOutputType(id, &media_type, 0)?;
                return Ok(());
            }
        }
    }
    bail!(Failure::Protocol(
        "encoder offers no matching compressed output"
    ))
}

#[cfg(test)]
mod tests;
