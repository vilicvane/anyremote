use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    mem::{ManuallyDrop, size_of},
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_INVALIDARG, HANDLE, HMODULE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::*,
        System::{
            Com::{BLOB, CoTaskMemFree, StructuredStorage::*},
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Threading::*,
            Variant::VT_BLOB,
        },
    },
    core::{Interface, PCWSTR, Ref, implement, s, w},
};

/// 100 ms shared-mode loopback ring buffer (in 100 ns units). Event-driven
/// capture still wakes every native ~10 ms engine quantum (zero added latency),
/// while providing ample safety headroom against host CPU preemption spikes.
const LOOPBACK_BUFFER_100NS: i64 = 1_000_000;
/// Idle detection delay before synthesizing trailing silence when a shared
/// render endpoint stops signaling loopback events on pause/stop.
const LOOPBACK_IDLE_DETECT: Duration = Duration::from_millis(25);
/// Cadence and frame count (10 ms @ 48 kHz) for synthetic loopback silence-tail
/// packets so host `SilenceGate` hangover completes in real time ahead of the
/// client's buffer drain even under 15.6 ms quantized Windows timer ticks.
const LOOPBACK_SYNTH_FRAMES: u32 = 480;
const LOOPBACK_SYNTH_INTERVAL: Duration = Duration::from_millis(10);
/// 250 ms of trailing silence covers host `SilenceGate` hangover (200 ms) plus
/// any unfinished Opus frame and the suppression transition packet, after which
/// the capture loop returns to `INFINITE` wait (0% idle CPU).
const LOOPBACK_IDLE_FLUSH_FRAMES: u32 = 12_000;

/// Two-stage idle-silence flusher for WASAPI render-endpoint loopback capture.
///
/// Classic `AUDCLNT_STREAMFLAGS_LOOPBACK | EVENTCALLBACK` stops signaling when
/// the last render stream pauses. Without flushing trailing silence, host
/// `SilenceGate` never completes its hangover tail and the client drains on
/// active audio, triggering a false underrun on pause.
struct IdleFlusher {
    enabled: bool,
    trailing_silent_frames: u32,
    last_real_packet_at: Option<Instant>,
    next_synth_at: Option<Instant>,
    emitted_synthetic: bool,
}

impl IdleFlusher {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            // Start already flushed so cold-start idle sleeps with INFINITE (0% CPU).
            trailing_silent_frames: LOOPBACK_IDLE_FLUSH_FRAMES,
            last_real_packet_at: None,
            next_synth_at: None,
            emitted_synthetic: false,
        }
    }

    fn on_real_packet(&mut self, frames: u32, flags: &mut u32, now: Instant) {
        if !self.enabled {
            return;
        }
        if self.emitted_synthetic {
            // Returning mid-hangover after synthetic zeros: tag discontinuity so
            // downstream encoders reset cleanly instead of splicing across a pause.
            *flags |= AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
            self.emitted_synthetic = false;
        }
        self.next_synth_at = None;
        self.last_real_packet_at = Some(now);
        if *flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
            self.trailing_silent_frames = self.trailing_silent_frames.saturating_add(frames);
        } else {
            self.trailing_silent_frames = 0;
        }
    }

    fn wait_timeout_ms(&self, now: Instant) -> u32 {
        if !self.enabled || self.trailing_silent_frames >= LOOPBACK_IDLE_FLUSH_FRAMES {
            return INFINITE;
        }
        let deadline = self
            .next_synth_at
            .or_else(|| self.last_real_packet_at.map(|t| t + LOOPBACK_IDLE_DETECT));
        match deadline {
            None => INFINITE,
            Some(at) => {
                let remaining = at.saturating_duration_since(now);
                if remaining.is_zero() {
                    0
                } else {
                    remaining.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32
                }
            }
        }
    }

    fn due_synthetic_packets(&mut self, now: Instant) -> u32 {
        if !self.enabled || self.trailing_silent_frames >= LOOPBACK_IDLE_FLUSH_FRAMES {
            self.next_synth_at = None;
            return 0;
        }
        let mut next = match self.next_synth_at {
            Some(at) => at,
            None => match self.last_real_packet_at {
                Some(t) if now >= t + LOOPBACK_IDLE_DETECT => t + LOOPBACK_IDLE_DETECT,
                _ => return 0,
            },
        };
        let mut count = 0u32;
        while now >= next && self.trailing_silent_frames < LOOPBACK_IDLE_FLUSH_FRAMES && count < 4 {
            count += 1;
            self.trailing_silent_frames = self
                .trailing_silent_frames
                .saturating_add(LOOPBACK_SYNTH_FRAMES);
            self.emitted_synthetic = true;
            next += LOOPBACK_SYNTH_INTERVAL;
        }
        self.next_synth_at =
            (self.trailing_silent_frames < LOOPBACK_IDLE_FLUSH_FRAMES).then_some(next);
        count
    }
}

/// Queries the native engine mix sample rate for an initialized `IAudioClient`.
/// Returns `None` on virtual devices (such as `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`)
/// that do not expose `GetMixFormat`.
unsafe fn client_mix_rate(client: &IAudioClient) -> Option<u32> {
    // SAFETY: read-only mix-format query on a live client; freed via CoTaskMemFree.
    let ptr = unsafe { client.GetMixFormat() }.ok()?;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: non-null WAVEFORMATEX allocated by WASAPI.
    let rate = unsafe { std::ptr::addr_of!((*ptr).nSamplesPerSec).read_unaligned() };
    // SAFETY: buffer allocated by GetMixFormat.
    unsafe { CoTaskMemFree(Some(ptr.cast())) };
    Some(rate)
}

type AvSetMmThreadCharacteristicsWFn = unsafe extern "system" fn(PCWSTR, *mut u32) -> *mut c_void;
type AvRevertMmThreadCharacteristicsFn = unsafe extern "system" fn(*mut c_void) -> i32;

struct AvrtApi {
    _module: HMODULE,
    set_characteristics: AvSetMmThreadCharacteristicsWFn,
    revert_characteristics: AvRevertMmThreadCharacteristicsFn,
}

// SAFETY: `avrt.dll` stays loaded for process lifetime and its exported
// function pointers are immutable and thread-safe.
unsafe impl Send for AvrtApi {}
// SAFETY: read-only function pointer table for a permanently loaded system DLL.
unsafe impl Sync for AvrtApi {}

static AVRT_API: OnceLock<Option<AvrtApi>> = OnceLock::new();

fn avrt_api() -> Option<&'static AvrtApi> {
    AVRT_API
        .get_or_init(|| {
            // SAFETY: loads standard system MMCSS `avrt.dll` when available.
            let module = unsafe { LoadLibraryW(w!("avrt.dll")) }.ok()?;
            // SAFETY: resolved symbols match the documented Win32 MMCSS ABI.
            unsafe {
                let set_characteristics: AvSetMmThreadCharacteristicsWFn = std::mem::transmute(
                    GetProcAddress(module, s!("AvSetMmThreadCharacteristicsW"))?,
                );
                let revert_characteristics: AvRevertMmThreadCharacteristicsFn = std::mem::transmute(
                    GetProcAddress(module, s!("AvRevertMmThreadCharacteristics"))?,
                );
                Some(AvrtApi {
                    _module: module,
                    set_characteristics,
                    revert_characteristics,
                })
            }
        })
        .as_ref()
}

/// RAII priority boost for real-time WASAPI capture and render threads.
///
/// Registers the current thread with Windows MMCSS (`"Pro Audio"`) when
/// available, or falls back to `THREAD_PRIORITY_HIGHEST`, and cleanly restores
/// the thread's original scheduling class on drop.
pub struct AudioThreadBoost {
    mmcss_handle: *mut c_void,
    previous_priority: Option<i32>,
}

impl AudioThreadBoost {
    /// Registers the current thread with MMCSS (`"Pro Audio"`) or elevates its
    /// priority to `THREAD_PRIORITY_HIGHEST` until the returned guard drops.
    pub fn enter() -> Self {
        if let Some(api) = avrt_api() {
            let mut task_index = 0u32;
            // SAFETY: `"Pro Audio"` is a NUL-terminated UTF-16 literal and `task_index` is valid.
            let handle = unsafe { (api.set_characteristics)(w!("Pro Audio"), &mut task_index) };
            if !handle.is_null() {
                return Self {
                    mmcss_handle: handle,
                    previous_priority: None,
                };
            }
        }
        // Fallback when MMCSS is unavailable or disabled: elevate thread priority.
        // Win32 defines `THREAD_PRIORITY_ERROR_RETURN` as `MAXLONG` (`i32::MAX`).
        // SAFETY: queries and adjusts only the current thread's scheduling priority.
        let previous_priority = unsafe {
            let thread = GetCurrentThread();
            let prev = GetThreadPriority(thread);
            if SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST).is_ok() && prev != i32::MAX {
                Some(prev)
            } else {
                None
            }
        };
        Self {
            mmcss_handle: std::ptr::null_mut(),
            previous_priority,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_mmcss_active(&self) -> bool {
        !self.mmcss_handle.is_null()
    }
}

impl Drop for AudioThreadBoost {
    fn drop(&mut self) {
        if !self.mmcss_handle.is_null() {
            if let Some(api) = avrt_api() {
                // SAFETY: reverts the exact MMCSS registration handle acquired on this thread.
                unsafe {
                    let _ = (api.revert_characteristics)(self.mmcss_handle);
                }
            }
        } else if let Some(prev) = self.previous_priority {
            // SAFETY: restores the exact prior thread priority on this thread.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(prev));
            }
        }
    }
}

pub const RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: CHANNELS,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

#[derive(Clone, Debug)]
pub struct FormatInfo {
    pub rate: u32,
    pub channels: u16,
}
impl From<&WAVEFORMATEX> for FormatInfo {
    fn from(f: &WAVEFORMATEX) -> Self {
        Self {
            rate: f.nSamplesPerSec,
            channels: f.nChannels,
        }
    }
}

/// Local microphones use the platform's communication processing. RAW is for
/// virtual ingress and diagnostics, not the default physical microphone policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Processing {
    Communications,
    System,
    Raw,
}
impl Processing {
    fn properties(self) -> AudioClientProperties {
        AudioClientProperties {
            cbSize: size_of::<AudioClientProperties>() as u32,
            bIsOffload: false.into(),
            eCategory: if self == Self::Communications {
                AudioCategory_Communications
            } else {
                AudioCategory_Other
            },
            Options: if self == Self::Raw {
                AUDCLNT_STREAMOPTIONS_RAW
            } else {
                AUDCLNT_STREAMOPTIONS_NONE
            },
        }
    }

    fn default_role(self) -> ERole {
        if self == Self::Communications {
            eCommunications
        } else {
            eConsole
        }
    }
}

#[derive(Clone, Debug)]
pub struct EndpointInfo {
    pub processing: Processing,
    // Acceptance of RAW does not prove that hardware/always-on effects vanish.
    pub raw_accepted: bool,
    pub fallback_reason: Option<String>,
    pub mix_format: FormatInfo,
    pub buffer_frames: u32,
    pub stream_latency_100ns: i64,
}

fn raw_unsupported(error: &windows::core::Error) -> bool {
    error.code() == AUDCLNT_E_RAW_MODE_UNSUPPORTED
}

/// Initializes a shared stream without starting capture/playback or changing
/// endpoint/global settings. Conversion is done by WASAPI at the device boundary.
/// Communications processing belongs at the local physical microphone; RAW
/// avoids adding a second processing stage at the remote virtual ingress.
pub fn open_endpoint(
    device: &IMMDevice,
    processing: Processing,
) -> Result<(IAudioClient, EndpointInfo)> {
    use windows::Win32::System::Com::*;
    let initialize = |processing: Processing| -> windows::core::Result<IAudioClient> {
        // SAFETY: device remains owned; initialized properties and PCM format live through these synchronous calls.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None)?;
            client
                .cast::<IAudioClient2>()?
                .SetClientProperties(&processing.properties())?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
                &format(),
                None,
            )?;
            Ok(client)
        }
    };
    let prefer_raw = processing == Processing::Raw;
    let (client, raw_accepted, fallback_reason) = match initialize(processing) {
        Ok(client) => (client, prefer_raw, None),
        // Retry only an explicit RAW capability failure, on a fresh client.
        // Device loss, privacy denial and other errors must remain failures.
        Err(e) if prefer_raw && raw_unsupported(&e) => (
            initialize(Processing::System).context("initialize endpoint without RAW support")?,
            false,
            Some(format!(
                "RAW unsupported by endpoint (0x{:08X})",
                e.code().0 as u32
            )),
        ),
        Err(e) => return Err(e).context("initialize audio endpoint"),
    };
    // SAFETY: GetMixFormat returns CoTaskMem-owned storage, copied before freeing; the client stays live.
    unsafe {
        let mix = client.GetMixFormat()?;
        ensure!(!mix.is_null(), "Missing audio engine format");
        let mix_format = FormatInfo::from(&*mix);
        CoTaskMemFree(Some(mix.cast()));
        let info = EndpointInfo {
            processing,
            raw_accepted,
            fallback_reason,
            mix_format,
            buffer_frames: client.GetBufferSize()?,
            stream_latency_100ns: client.GetStreamLatency()?,
        };
        Ok((client, info))
    }
}

pub struct Event(HANDLE);
// Kernel events are thread-safe synchronization objects. Ownership stays with
// this wrapper; shared users retain an Arc until their waits have ended.
// SAFETY: an owned kernel event has no thread affinity; ownership prevents use after CloseHandle.
unsafe impl Send for Event {}
// SAFETY: Windows permits concurrent event waits/signals; Arc keeps the handle alive.
unsafe impl Sync for Event {}
impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: no borrowed security descriptor or name; this wrapper owns the new event.
        Ok(Self(unsafe { CreateEventW(None, false, false, None)? }))
    }
    pub fn handle(&self) -> HANDLE {
        self.0
    }
    pub fn manual() -> Result<Self> {
        // SAFETY: the unnamed manual-reset event is owned by this wrapper.
        Ok(Self(unsafe { CreateEventW(None, true, false, None)? }))
    }
    pub fn signal(&self) {
        // SAFETY: self owns a live event handle for the duration of SetEvent.
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the unique event wrapper closes the handle once, after its final Arc drops.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activation {
    sender: Mutex<Option<mpsc::Sender<windows::core::Result<IAudioClient>>>>,
    // Keep activation storage alive even if the caller's failure deadline expires.
    params: AUDIOCLIENT_ACTIVATION_PARAMS,
}
impl IActivateAudioInterfaceCompletionHandler_Impl for Activation_Impl {
    fn ActivateCompleted(
        &self,
        operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        // SAFETY: COM supplies a live callback operation; returned interface and HRESULT are checked before casting.
        let result = (|| unsafe {
            let mut hr = windows::core::HRESULT(0);
            let mut interface = None;
            operation.ok()?.GetActivateResult(&mut hr, &mut interface)?;
            hr.ok()?;
            interface.ok_or_else(windows::core::Error::empty)?.cast()
        })();
        if let Some(sender) = self.sender.lock().unwrap().take() {
            let _ = sender.send(result);
        }
        Ok(())
    }
}

pub fn activate(pid: u32) -> Result<IAudioClient> {
    ensure!(pid != 0, "process capture requires an explicit nonzero PID");
    activate_process_loopback(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)
}

pub fn activate_session_loopback() -> Result<IAudioClient> {
    activate_process_loopback(
        std::process::id(),
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    )
}

fn activate_process_loopback(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient> {
    let (sender, receiver) = mpsc::channel();
    let activation = windows::core::ComObject::new(Activation {
        sender: Mutex::new(Some(sender)),
        params: AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: mode,
                },
            },
        },
    });
    // VT_BLOB borrows callback-owned storage. PROPVARIANT's automatic Drop would
    // incorrectly CoTaskMemFree that borrowed pointer after activation.
    let params = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&activation.params as *const AUDIOCLIENT_ACTIVATION_PARAMS)
                            .cast_mut()
                            .cast(),
                    },
                },
                ..Default::default()
            }),
        },
    });
    let callback: IActivateAudioInterfaceCompletionHandler = activation.into_interface();
    // SAFETY: the callback owns activation params, including after the timeout; VT_BLOB borrows that stable storage.
    let _operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*params),
            &callback,
        )
    }
    .context("activate process audio interface")?;
    receiver
        .recv_timeout(Duration::from_secs(10))
        .context("audio activation deadline")?
        .context("process loopback activation result")
}

// Device callbacks only signal an event. COM registration is owned by the
// capture thread and removed before releasing the notification interface.
#[implement(IMMNotificationClient)]
struct DeviceNotification {
    id: String,
    follow_default: bool,
    flow: EDataFlow,
    default_role: ERole,
    changed: Arc<Event>,
}
impl DeviceNotification_Impl {
    fn matches(&self, id: &PCWSTR) -> bool {
        // SAFETY: the notification API owns this non-null terminated ID for the callback duration.
        !id.is_null() && unsafe { id.to_string() }.is_ok_and(|id| id == self.id)
    }
}
impl IMMNotificationClient_Impl for DeviceNotification_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if self.matches(id) && state != DEVICE_STATE_ACTIVE {
            self.changed.signal();
        }
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        if self.matches(id) {
            self.changed.signal();
        }
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if self.follow_default
            && flow == self.flow
            && role == self.default_role
            && !self.matches(id)
        {
            self.changed.signal();
        }
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _: &PCWSTR,
        _: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}
struct DeviceWatch {
    enumerator: IMMDeviceEnumerator,
    callback: IMMNotificationClient,
    changed: Arc<Event>,
}
impl DeviceWatch {
    fn new(
        enumerator: IMMDeviceEnumerator,
        device: &IMMDevice,
        follow_default: bool,
        flow: EDataFlow,
        default_role: ERole,
    ) -> Result<Self> {
        // SAFETY: enumerator/device remain owned; GetId storage is copied/freed and callback registration is retained by DeviceWatch.
        unsafe {
            let id = device.GetId()?;
            let text = id.to_string();
            windows::Win32::System::Com::CoTaskMemFree(Some(id.0.cast()));
            let text = text?;
            let changed = Arc::new(Event::manual()?);
            let callback: IMMNotificationClient = DeviceNotification {
                id: text.clone(),
                follow_default,
                flow,
                default_role,
                changed: changed.clone(),
            }
            .into();
            enumerator.RegisterEndpointNotificationCallback(&callback)?;
            let watch = Self {
                enumerator,
                callback,
                changed,
            };
            ensure!(
                device.GetState()? == DEVICE_STATE_ACTIVE,
                "Audio endpoint became unavailable"
            );
            if follow_default {
                // Close the selection/registration race: a default change before
                // RegisterEndpointNotificationCallback would otherwise be missed.
                let current = watch
                    .enumerator
                    .GetDefaultAudioEndpoint(flow, default_role)?;
                let current_id = current.GetId()?;
                let current_text = current_id.to_string();
                windows::Win32::System::Com::CoTaskMemFree(Some(current_id.0.cast()));
                if current_text? != text {
                    watch.changed.signal();
                }
            }
            Ok(watch)
        }
    }
}
impl Drop for DeviceWatch {
    fn drop(&mut self) {
        // SAFETY: the registration and both COM interfaces remain alive until unregistration completes.
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.callback);
        }
    }
}

pub struct Packet {
    pub pcm: Vec<u8>,
    pub frames: u32,
    pub flags: u32,
    pub device_position: u64,
    pub qpc_100ns: u64,
}
pub struct Capture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    ready: Event,
    target: Option<HANDLE>,
    device_watch: Option<DeviceWatch>,
    /// True when WASAPI `AUTOCONVERTPCM` resamples a non-48 kHz hardware device
    /// (e.g. 44.1 kHz RDP `Remote Audio` or 16 kHz Bluetooth HFP mic). In that
    /// mode `pu64DevicePosition` advances in native device frames (e.g. +441)
    /// rather than 48 kHz output frames (+480), so we normalize it to 0.
    normalize_device_position: bool,
    /// True for render-endpoint loopback captures that stop signaling when
    /// playback pauses and need bounded idle-silence flushing.
    endpoint_loopback: bool,
    pub endpoint_info: Option<EndpointInfo>,
}
impl Capture {
    pub fn start(pid: u32) -> Result<Self> {
        // SAFETY: PID is an opaque identifier; the returned handle is owned and closed on every path.
        let target = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?
        };
        // SAFETY: target, client, format and event remain owned; GetService and Start precede publishing the complete capture.
        let result = (|| unsafe {
            ensure!(
                WaitForSingleObject(target, 0) == WAIT_TIMEOUT,
                "target process exited"
            );
            let client = activate(pid)?;
            Self::initialize_loopback_buffer(
                &client,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            )
            .context("initialize process capture")?;
            let ready = Event::new()?;
            client.SetEventHandle(ready.handle())?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                ready,
                target: Some(target),
                device_watch: None,
                normalize_device_position: true,
                endpoint_loopback: false,
                endpoint_info: None,
            })
        })();
        if result.is_err() {
            // SAFETY: initialization failed before ownership transferred into Capture, so this closes the local process handle once.
            unsafe {
                let _ = CloseHandle(target);
            }
        }
        result
    }
    /// Initializes a shared-mode loopback `IAudioClient` preferring a 100 ms
    /// ring buffer (CPU preemption headroom) and `SRC_DEFAULT_QUALITY` (so
    /// 44.1 kHz endpoints such as RDP `Remote Audio` resample to 48 kHz with
    /// WASAPI's polyphase sinc converter instead of legacy linear SRC),
    /// falling back gracefully on older Windows builds if either is rejected.
    unsafe fn initialize_loopback_buffer(
        client: &IAudioClient,
        stream_flags: u32,
    ) -> windows::core::Result<()> {
        let fmt = format();
        let hq_flags = stream_flags | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let attempts = [
            (hq_flags, LOOPBACK_BUFFER_100NS),
            (hq_flags, 0),
            (stream_flags, LOOPBACK_BUFFER_100NS),
            (stream_flags, 0),
        ];
        let mut last_err = None;
        for (flags, duration) in attempts {
            // SAFETY: caller supplies a freshly activated `IAudioClient` on this MTA thread.
            match unsafe {
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, duration, 0, &fmt, None)
            } {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.code() == E_INVALIDARG
                        || error.code() == AUDCLNT_E_BUFFER_SIZE_ERROR =>
                {
                    last_err = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_err.expect("at least one loopback initialize attempt ran"))
    }

    /// Initializes an already-activated loopback `IAudioClient` for event-driven
    /// 48 kHz stereo PCM capture.
    unsafe fn init_loopback_client(
        client: IAudioClient,
        device_watch: Option<DeviceWatch>,
        endpoint_loopback: bool,
    ) -> Result<Self> {
        // SAFETY: caller supplies a freshly activated `IAudioClient` on this MTA thread.
        unsafe {
            let normalize_device_position = client_mix_rate(&client) != Some(RATE);
            Self::initialize_loopback_buffer(
                &client,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            )?;
            let ready = Event::new()?;
            client.SetEventHandle(ready.handle())?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                ready,
                target: None,
                device_watch,
                normalize_device_position,
                endpoint_loopback,
                endpoint_info: None,
            })
        }
    }

    /// Standard WASAPI render-endpoint loopback (`eRender`, `eConsole`).
    ///
    /// Preferred for session-wide loopback on both Windows 10 and Windows 11:
    /// unlike `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` (which hard-caps its ring
    /// to a single 10 ms / 480-frame packet and excludes child apps launched by
    /// `anyremote-windows-host.exe`), endpoint loopback allocates a true 100 ms
    /// (4,800-frame) kernel ring, captures all session apps including host-launched
    /// children, and installs a `DeviceWatch` to reopen seamlessly on endpoint swap.
    unsafe fn start_default_render_loopback() -> Result<Self> {
        use windows::Win32::System::Com::*;
        // SAFETY: MTA is initialized by the caller; COM objects stay owned for setup.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("default render endpoint for loopback")?;
            let device_watch = DeviceWatch::new(enumerator, &device, true, eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None)?;
            Self::init_loopback_client(client, Some(device_watch), true)
                .context("initialize default render loopback capture")
        }
    }

    pub fn start_session_loopback() -> Result<Self> {
        // SAFETY: client, format and event remain owned; GetService and Start precede publishing the complete capture.
        unsafe {
            match Self::start_default_render_loopback() {
                Ok(capture) => Ok(capture),
                Err(default_err) => activate_session_loopback()
                    .and_then(|client| Self::init_loopback_client(client, None, false))
                    .with_context(|| {
                        format!(
                            "session loopback failed after default render loopback error ({default_err:#})"
                        )
                    }),
            }
        }
    }
    /// Opens an explicitly selected capture endpoint, or the current default
    /// microphone matching `processing` (`eCommunications` for
    /// [`Processing::Communications`], `eConsole` otherwise). Call only after
    /// the user enables forwarding.
    pub fn capture_device(endpoint: Option<&str>, processing: Processing) -> Result<Self> {
        if let Some(id) = endpoint {
            ensure!(
                !id.is_empty() && !id.contains('\0') && id.len() <= 32768,
                "invalid audio endpoint ID"
            );
        }
        let default_role = processing.default_role();
        use windows::Win32::System::Com::*;
        // SAFETY: the endpoint string is validated and terminated; enumerator/device/watch stay alive through setup.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
            let device = if let Some(id) = endpoint {
                let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
                enumerator.GetDevice(PCWSTR(wide.as_ptr()))?
            } else {
                enumerator
                    .GetDefaultAudioEndpoint(eCapture, default_role)
                    .context("default microphone")?
            };
            let direction: IMMEndpoint = device.cast()?;
            ensure!(
                direction.GetDataFlow()? == eCapture,
                "Selected device is not a microphone"
            );
            let device_watch = DeviceWatch::new(
                enumerator,
                &device,
                endpoint.is_none(),
                eCapture,
                default_role,
            )?;
            let (client, endpoint_info) =
                open_endpoint(&device, processing).context("initialize microphone capture")?;
            let normalize_device_position = endpoint_info.mix_format.rate != RATE;
            let ready = Event::new()?;
            client.SetEventHandle(ready.handle())?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                ready,
                target: None,
                device_watch: Some(device_watch),
                normalize_device_position,
                endpoint_loopback: false,
                endpoint_info: Some(endpoint_info),
            })
        }
    }
    pub fn run_until(
        &self,
        stop: HANDLE,
        mut consume: impl FnMut(Packet) -> Result<bool>,
    ) -> Result<crate::StopReason> {
        let mut slot: Option<Packet> = None;
        self.run_until_inner(
            stop,
            &mut slot,
            |slot, data, frames, flags, device_position, qpc_100ns| {
                ensure!(frames <= RATE, "oversized audio packet: {frames}");
                let pcm = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    vec![0; frames as usize * 4]
                } else {
                    ensure!(!data.is_null(), "missing non-silent audio samples");
                    // SAFETY: caller holds a live WASAPI capture buffer of `frames` stereo i16 frames.
                    unsafe { std::slice::from_raw_parts(data, frames as usize * 4) }.to_vec()
                };
                *slot = Some(Packet {
                    pcm,
                    frames,
                    flags,
                    device_position,
                    qpc_100ns,
                });
                Ok(())
            },
            |slot| consume(slot.take().expect("packet populated before consume")),
        )
    }

    pub fn run_until_reusing(
        &self,
        stop: HANDLE,
        mut consume: impl FnMut(&crate::Packet) -> Result<bool>,
    ) -> Result<crate::StopReason> {
        let mut state = (
            crate::Packet {
                pcm: Vec::new(),
                frames: 0,
                device_position: 0,
                qpc_100ns: 0,
                timestamp_valid: false,
                discontinuity: false,
                silent: false,
            },
            false,
        );
        self.run_until_inner(
            stop,
            &mut state,
            |(packet, pcm_is_zeroed), data, frames, flags, device_position, qpc_100ns| {
                // SAFETY: caller holds a live WASAPI capture buffer of `frames` stereo i16 frames.
                unsafe {
                    fill_packet_pcm(&mut packet.pcm, pcm_is_zeroed, data, frames, flags)?;
                }
                packet.frames = frames;
                packet.device_position = device_position;
                packet.qpc_100ns = qpc_100ns;
                packet.timestamp_valid = flags & 4 == 0;
                packet.discontinuity = flags & 1 != 0;
                packet.silent = flags & 2 != 0;
                Ok(())
            },
            |(packet, _)| consume(packet),
        )
    }

    fn run_until_inner<S>(
        &self,
        stop: HANDLE,
        state: &mut S,
        mut copy_buffer: impl FnMut(&mut S, *const u8, u32, u32, u64, u64) -> Result<()>,
        mut consume: impl FnMut(&mut S) -> Result<bool>,
    ) -> Result<crate::StopReason> {
        let _boost = AudioThreadBoost::enter();
        let mut idle_flusher = IdleFlusher::new(self.endpoint_loopback);
        let mut handles = Vec::with_capacity(4);
        handles.push(stop);
        let target_index = self.target.map(|target| {
            let i = handles.len() as u32;
            handles.push(target);
            i
        });
        let device_index = self.device_watch.as_ref().map(|watch| {
            let i = handles.len() as u32;
            handles.push(watch.changed.handle());
            i
        });
        let ready_index = handles.len() as u32;
        handles.push(self.ready.handle());
        // SAFETY: all waited handles are owned for this call; each WASAPI buffer is validated, copied and released before invoking user code.
        unsafe {
            loop {
                let wait_ms = idle_flusher.wait_timeout_ms(Instant::now());
                let wait = WaitForMultipleObjects(&handles, false, wait_ms);
                if wait == WAIT_OBJECT_0 {
                    return Ok(crate::StopReason::Cancelled);
                }
                if device_index.is_some_and(|i| wait.0 == WAIT_OBJECT_0.0 + i) {
                    return Ok(crate::StopReason::DeviceChanged);
                }
                let exited = target_index.is_some_and(|i| wait.0 == WAIT_OBJECT_0.0 + i);
                if exited {
                    return Ok(crate::StopReason::ProcessExited);
                }
                if wait == WAIT_TIMEOUT {
                    // Drain any queued real packets first in case WASAPI woke concurrently.
                    if self.capture.GetNextPacketSize()? == 0 {
                        let synth_count = idle_flusher.due_synthetic_packets(Instant::now());
                        let synth_flags = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
                            | AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32;
                        for _ in 0..synth_count {
                            copy_buffer(
                                state,
                                std::ptr::null(),
                                LOOPBACK_SYNTH_FRAMES,
                                synth_flags,
                                0,
                                0,
                            )?;
                            if !consume(state)? {
                                return Ok(crate::StopReason::ConsumerStopped);
                            }
                            if WaitForSingleObject(stop, 0) == WAIT_OBJECT_0 {
                                return Ok(crate::StopReason::Cancelled);
                            }
                            if self.device_watch.as_ref().is_some_and(|w| {
                                WaitForSingleObject(w.changed.handle(), 0) == WAIT_OBJECT_0
                            }) {
                                return Ok(crate::StopReason::DeviceChanged);
                            }
                        }
                        continue;
                    }
                } else if wait.0 != WAIT_OBJECT_0.0 + ready_index {
                    return Err(windows::core::Error::from_thread()).context("wait for audio");
                }
                while self.capture.GetNextPacketSize()? != 0 {
                    let (mut data, mut frames, mut flags, mut device_position, mut qpc_100ns) =
                        (std::ptr::null_mut(), 0, 0, 0, 0);
                    self.capture.GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        Some(&mut device_position),
                        Some(&mut qpc_100ns),
                    )?;
                    idle_flusher.on_real_packet(frames, &mut flags, Instant::now());
                    if self.normalize_device_position {
                        device_position = 0;
                    }
                    let result =
                        copy_buffer(state, data, frames, flags, device_position, qpc_100ns);
                    self.capture.ReleaseBuffer(frames)?;
                    result?;
                    if !consume(state)? {
                        return Ok(crate::StopReason::ConsumerStopped);
                    }
                    if WaitForSingleObject(stop, 0) == WAIT_OBJECT_0 {
                        return Ok(crate::StopReason::Cancelled);
                    }
                    if self
                        .target
                        .is_some_and(|p| WaitForSingleObject(p, 0) == WAIT_OBJECT_0)
                    {
                        return Ok(crate::StopReason::ProcessExited);
                    }
                    if self.device_watch.as_ref().is_some_and(|w| {
                        WaitForSingleObject(w.changed.handle(), 0) == WAIT_OBJECT_0
                    }) {
                        return Ok(crate::StopReason::DeviceChanged);
                    }
                }
            }
        }
    }
}
/// Copies a live WASAPI capture buffer into `pcm`, reusing its allocation
/// across packets and skipping zero-fills across consecutive silent buffers.
///
/// # Safety
/// When `AUDCLNT_BUFFERFLAGS_SILENT` is not set in `flags` and `frames <= RATE`,
/// `data` must be null (rejected with an error) or readable for `frames * 4` bytes.
unsafe fn fill_packet_pcm(
    pcm: &mut Vec<u8>,
    pcm_is_zeroed: &mut bool,
    data: *const u8,
    frames: u32,
    flags: u32,
) -> Result<()> {
    ensure!(frames <= RATE, "oversized audio packet: {frames}");
    let bytes = frames as usize * 4;
    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
        if *pcm_is_zeroed {
            if pcm.len() != bytes {
                pcm.resize(bytes, 0);
            }
        } else {
            pcm.clear();
            pcm.resize(bytes, 0);
            *pcm_is_zeroed = true;
        }
    } else {
        ensure!(!data.is_null(), "missing non-silent audio samples");
        pcm.clear();
        // SAFETY: caller guarantees `data` is readable for `frames * 4` bytes.
        pcm.extend_from_slice(unsafe { std::slice::from_raw_parts(data, bytes) });
        *pcm_is_zeroed = false;
    }
    Ok(())
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: Capture owns the started client and optional process handle; Stop precedes resource release.
        unsafe {
            let _ = self.client.Stop();
            if let Some(target) = self.target {
                let _ = CloseHandle(target);
            }
        }
    }
}

/// `PKEY_Device_FriendlyName` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 14).
const PKEY_DEVICE_FRIENDLY_NAME: windows::Win32::Foundation::PROPERTYKEY =
    windows::Win32::Foundation::PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };

pub fn list_microphones() -> Result<Vec<crate::MicrophoneDevice>> {
    use windows::Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize, STGM_READ,
            },
            Variant::VT_LPWSTR,
        },
    };

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: paired with successful CoInitializeEx on the same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    // SAFETY: initializes MTA on this thread if COM is uninitialized; tolerates existing STA.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com = if hr.is_ok() {
        ComGuard(true)
    } else if hr == RPC_E_CHANGED_MODE {
        ComGuard(false)
    } else {
        return Err(windows::core::Error::from(hr)).context("initialize COM for microphone list");
    };

    // SAFETY: queries MMDeviceEnumerator active capture endpoints and reads their friendly names.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("create MMDeviceEnumerator")?;

        let default_id = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
            .ok()
            .and_then(|dev| {
                let raw = dev.GetId().ok()?;
                let s = raw.to_string().ok();
                CoTaskMemFree(Some(raw.0.cast()));
                s
            });

        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .context("enumerate active capture endpoints")?;
        let count = collection.GetCount().context("count capture endpoints")?;
        let mut devices = Vec::with_capacity(count as usize);
        for index in 0..count {
            let Ok(device) = collection.Item(index) else {
                continue;
            };
            let Ok(raw_id) = device.GetId() else {
                continue;
            };
            let id = raw_id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(raw_id.0.cast()));
            if id.is_empty() {
                continue;
            }
            let mut name = String::new();
            if let Ok(store) = device.OpenPropertyStore(STGM_READ)
                && let Ok(mut prop) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME)
            {
                if prop.vt() == VT_LPWSTR {
                    let ptr = prop.Anonymous.Anonymous.Anonymous.pwszVal;
                    if !ptr.is_null() {
                        name = ptr.to_string().unwrap_or_default();
                    }
                }
                let _ = PropVariantClear(&mut prop);
            }
            if name.trim().is_empty() {
                name = id.clone();
            }
            let is_default = default_id.as_deref() == Some(id.as_str());
            devices.push(crate::MicrophoneDevice {
                id,
                name,
                is_default,
            });
        }
        devices.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(devices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_fallback_does_not_mask_privacy_device_or_format_errors() {
        use windows::Win32::Foundation::E_ACCESSDENIED;
        assert!(raw_unsupported(&windows::core::Error::from_hresult(
            AUDCLNT_E_RAW_MODE_UNSUPPORTED
        )));
        for code in [
            E_ACCESSDENIED,
            AUDCLNT_E_DEVICE_INVALIDATED,
            AUDCLNT_E_UNSUPPORTED_FORMAT,
        ] {
            assert!(!raw_unsupported(&windows::core::Error::from_hresult(code)));
        }
    }

    #[test]
    fn idle_flusher_cold_start_and_active_audio_behavior() {
        let t0 = Instant::now();
        let mut disabled = IdleFlusher::new(false);
        assert_eq!(disabled.wait_timeout_ms(t0), INFINITE);
        let mut flags = 0u32;
        disabled.on_real_packet(480, &mut flags, t0);
        assert_eq!(disabled.wait_timeout_ms(t0), INFINITE);
        assert_eq!(
            disabled.due_synthetic_packets(t0 + Duration::from_secs(1)),
            0
        );

        let mut flusher = IdleFlusher::new(true);
        // Cold-start sleeps infinitely (0% idle CPU) until audio actually plays.
        assert_eq!(flusher.wait_timeout_ms(t0), INFINITE);
        assert_eq!(
            flusher.due_synthetic_packets(t0 + Duration::from_secs(1)),
            0
        );

        // Active non-silent packet arms the 25 ms idle detector.
        flusher.on_real_packet(480, &mut flags, t0);
        assert_eq!(flags, 0);
        assert_eq!(
            flusher.wait_timeout_ms(t0),
            LOOPBACK_IDLE_DETECT.as_millis() as u32
        );
        // Another real packet arriving at 10 ms resets the detector without synthesizing.
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(flusher.due_synthetic_packets(t1), 0);
        flusher.on_real_packet(480, &mut flags, t1);
        assert_eq!(flags, 0);
        assert_eq!(
            flusher.wait_timeout_ms(t1),
            LOOPBACK_IDLE_DETECT.as_millis() as u32
        );
    }

    #[test]
    fn idle_flusher_flushes_trailing_silence_under_quantized_ticks_then_sleeps() {
        let t0 = Instant::now();
        let mut flusher = IdleFlusher::new(true);
        let mut active_flags = 0u32;
        flusher.on_real_packet(480, &mut active_flags, t0);

        // One real silent packet (480 frames) arrives before WASAPI goes quiet.
        let mut silent_flags = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
        let t1 = t0 + Duration::from_millis(10);
        flusher.on_real_packet(480, &mut silent_flags, t1);

        // Advance past idle detect and simulate coarse 16 ms Windows timer ticks.
        let mut now = t1 + LOOPBACK_IDLE_DETECT;
        let mut emitted = 0u32;
        for _ in 0..40 {
            let count = flusher.due_synthetic_packets(now);
            assert!(count <= 4, "per-tick synthetic burst must stay bounded");
            emitted += count;
            if flusher.wait_timeout_ms(now) == INFINITE {
                break;
            }
            now += Duration::from_millis(16);
        }

        // 480 real silent frames + 24 synthetic packets (11,520 frames) = 12,000 frames (250 ms).
        assert_eq!(emitted, 24);
        assert_eq!(flusher.wait_timeout_ms(now), INFINITE);
        assert_eq!(
            flusher.due_synthetic_packets(now + Duration::from_secs(1)),
            0
        );
    }

    #[test]
    fn idle_flusher_tags_discontinuity_on_mid_hangover_resume() {
        let t0 = Instant::now();
        let mut flusher = IdleFlusher::new(true);
        let mut flags = 0u32;
        flusher.on_real_packet(480, &mut flags, t0);

        let t_idle = t0 + LOOPBACK_IDLE_DETECT;
        assert_eq!(flusher.due_synthetic_packets(t_idle), 1);
        assert_ne!(flusher.wait_timeout_ms(t_idle), INFINITE);

        // Real audio resumes mid-hangover: must tag DATA_DISCONTINUITY once.
        let mut resume_flags = 0u32;
        flusher.on_real_packet(480, &mut resume_flags, t_idle + Duration::from_millis(5));
        assert_ne!(
            resume_flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32,
            0
        );

        // Next real packet carries no discontinuity.
        let mut next_flags = 0u32;
        flusher.on_real_packet(480, &mut next_flags, t_idle + Duration::from_millis(15));
        assert_eq!(next_flags, 0);
    }

    #[test]
    fn audio_thread_boost_acquires_and_restores_cleanly() {
        // SAFETY: reads current thread priority before and after guard scope.
        let before = unsafe { GetThreadPriority(GetCurrentThread()) };
        {
            let boost = AudioThreadBoost::enter();
            assert!(
                boost.is_mmcss_active() || boost.previous_priority.is_some(),
                "AudioThreadBoost should engage MMCSS Pro Audio or elevate thread priority"
            );
        }
        // SAFETY: reads current thread priority after guard drop.
        let after = unsafe { GetThreadPriority(GetCurrentThread()) };
        assert_eq!(before, after);
    }

    #[test]
    fn default_render_loopback_initializes_when_render_endpoint_exists() {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        };
        // SAFETY: paired COM MTA initialization for this test thread.
        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    // SAFETY: balances successful CoInitializeEx on this thread.
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _guard = ComGuard(com_ok);
        // SAFETY: check whether this host/runner has an active default render endpoint.
        let has_render = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(
                &MMDeviceEnumerator,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .and_then(|e| e.GetDefaultAudioEndpoint(eRender, eConsole))
            .is_ok()
        };
        if !has_render {
            return;
        }
        // SAFETY: MTA is active on this thread and Capture is dropped before ComGuard.
        let capture = unsafe { Capture::start_default_render_loopback() }
            .expect("default render loopback should initialize when a render endpoint exists");
        drop(capture);
    }

    #[test]
    fn fill_packet_pcm_reuses_allocation_and_preserves_silent_zero_bytes() {
        let mut pcm = Vec::new();
        let mut is_zeroed = false;
        let sample = [1u8, 2, 3, 4, 5, 6, 7, 8];

        // SAFETY: `sample` contains 2 stereo i16 frames (8 bytes).
        unsafe { fill_packet_pcm(&mut pcm, &mut is_zeroed, sample.as_ptr(), 2, 0).unwrap() };
        assert_eq!(pcm, sample);
        assert!(!is_zeroed);
        let cap_ptr = pcm.as_ptr();

        // Transitioning to silence clears non-zero bytes and marks buffer zeroed.
        // SAFETY: silent flag does not dereference `data`.
        unsafe {
            fill_packet_pcm(
                &mut pcm,
                &mut is_zeroed,
                std::ptr::null(),
                2,
                AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
            )
            .unwrap()
        };
        assert_eq!(pcm, vec![0u8; 8]);
        assert!(is_zeroed);
        assert_eq!(pcm.as_ptr(), cap_ptr);

        // Consecutive silent packets reuse the exact allocation without reallocating.
        // SAFETY: silent flag does not dereference `data`.
        unsafe {
            fill_packet_pcm(
                &mut pcm,
                &mut is_zeroed,
                std::ptr::null(),
                2,
                AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
            )
            .unwrap()
        };
        assert_eq!(pcm, vec![0u8; 8]);
        assert!(is_zeroed);
        assert_eq!(pcm.as_ptr(), cap_ptr);

        // Non-silent packet after silence overwrites cleanly and clears zero flag.
        // SAFETY: `sample` contains 2 stereo i16 frames (8 bytes).
        unsafe { fill_packet_pcm(&mut pcm, &mut is_zeroed, sample.as_ptr(), 2, 0).unwrap() };
        assert_eq!(pcm, sample);
        assert!(!is_zeroed);
        assert_eq!(pcm.as_ptr(), cap_ptr);
    }
}
