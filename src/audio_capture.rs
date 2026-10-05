//! Process-tree WASAPI capture. The caller owns the MTA and stop deadline.
//! Capture is independent of a render endpoint; applications may still need one.
#![allow(dead_code)]
use anyhow::{Context, Result, ensure};
use std::{
    mem::{ManuallyDrop, size_of},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::*,
        System::{
            Com::{BLOB, StructuredStorage::*},
            Threading::*,
            Variant::VT_BLOB,
        },
    },
    core::{Interface, PCWSTR, Ref, implement},
};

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

pub struct Event(HANDLE);
// Kernel events are thread-safe synchronization objects. Ownership stays with
// this wrapper; shared users retain an Arc until their waits have ended.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Event {
    pub fn new() -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, false, false, None)? }))
    }
    pub fn handle(&self) -> HANDLE {
        self.0
    }
    pub fn manual() -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, true, false, None)? }))
    }
    pub fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
}
impl Drop for Event {
    fn drop(&mut self) {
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
    let (sender, receiver) = mpsc::channel();
    let activation = windows::core::ComObject::new(Activation {
        sender: Mutex::new(Some(sender)),
        params: AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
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
    changed: Arc<Event>,
}
impl DeviceNotification_Impl {
    fn matches(&self, id: &PCWSTR) -> bool {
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
        if self.follow_default && flow == eCapture && role == eCommunications && !self.matches(id) {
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
    ) -> Result<Self> {
        unsafe {
            let id = device.GetId()?;
            let text = id.to_string();
            windows::Win32::System::Com::CoTaskMemFree(Some(id.0.cast()));
            let changed = Arc::new(Event::manual()?);
            let callback: IMMNotificationClient = DeviceNotification {
                id: text?,
                follow_default,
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
                "Microphone became unavailable"
            );
            Ok(watch)
        }
    }
}
impl Drop for DeviceWatch {
    fn drop(&mut self) {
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
}
impl Capture {
    pub fn start(pid: u32) -> Result<Self> {
        let target = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?
        };
        let result = (|| unsafe {
            ensure!(
                WaitForSingleObject(target, 0) == WAIT_TIMEOUT,
                "target process exited"
            );
            let client = activate(pid)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    0,
                    0,
                    &format(),
                    None,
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
            })
        })();
        if result.is_err() {
            unsafe {
                let _ = CloseHandle(target);
            }
        }
        result
    }
    /// Opens an explicitly selected capture endpoint, or the current default
    /// communications microphone. Call only after the user enables forwarding.
    pub fn microphone(endpoint: Option<&str>) -> Result<Self> {
        use windows::Win32::System::Com::*;
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
            let device = if let Some(id) = endpoint {
                let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
                enumerator.GetDevice(PCWSTR(wide.as_ptr()))?
            } else {
                enumerator
                    .GetDefaultAudioEndpoint(eCapture, eCommunications)
                    .context("default communications microphone")?
            };
            let direction: IMMEndpoint = device.cast()?;
            ensure!(
                direction.GetDataFlow()? == eCapture,
                "Selected device is not a microphone"
            );
            let device_watch = DeviceWatch::new(enumerator, &device, endpoint.is_none())?;
            let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    0,
                    0,
                    &format(),
                    None,
                )
                .context("initialize microphone capture")?;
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
            })
        }
    }
    /// A probe lifetime/failure deadline, not a capture timer. Packets follow WASAPI events.
    pub fn run(&self, duration: Duration, consume: impl FnMut(Packet) -> Result<()>) -> Result<()> {
        self.run_inner(Some(Instant::now() + duration), None, consume)
    }
    pub fn run_until(&self, stop: HANDLE, consume: impl FnMut(Packet) -> Result<()>) -> Result<()> {
        self.run_inner(None, Some(stop), consume)
    }
    fn run_inner(
        &self,
        deadline: Option<Instant>,
        stop: Option<HANDLE>,
        mut consume: impl FnMut(Packet) -> Result<()>,
    ) -> Result<()> {
        unsafe {
            loop {
                let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                if remaining.is_some_and(|r| r.is_zero()) {
                    return Ok(());
                }
                let mut handles = vec![self.ready.handle()];
                if let Some(target) = self.target {
                    handles.push(target);
                }
                if let Some(stop) = stop {
                    handles.insert(0, stop);
                }
                let invalidated_index = self.device_watch.as_ref().map(|watch| {
                    let index = handles.len() as u32;
                    handles.push(watch.changed.handle());
                    index
                });
                let wait = WaitForMultipleObjects(
                    &handles,
                    false,
                    remaining.map_or(INFINITE, |r| {
                        r.as_millis().max(1).min(u32::MAX as u128 - 1) as u32
                    }),
                );
                if wait == WAIT_TIMEOUT || (stop.is_some() && wait == WAIT_OBJECT_0) {
                    return Ok(());
                }
                let ready_index = u32::from(stop.is_some());
                ensure!(
                    !invalidated_index.is_some_and(|i| wait.0 == WAIT_OBJECT_0.0 + i),
                    "Microphone removed or default changed; enable it again to select a device"
                );
                let exited = self.target.is_some() && wait.0 == WAIT_OBJECT_0.0 + ready_index + 1;
                ensure!(
                    exited || wait.0 == WAIT_OBJECT_0.0 + ready_index,
                    "audio wait failed: {wait:?}"
                );
                // Drain packets already available at process exit, then stop.
                // Do not add a timed grace period or follow a reused PID.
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
                    let result = (|| {
                        ensure!(frames <= RATE, "oversized audio packet: {frames}");
                        let pcm = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                            vec![0; frames as usize * 4]
                        } else {
                            ensure!(!data.is_null(), "missing non-silent audio samples");
                            std::slice::from_raw_parts(data, frames as usize * 4).to_vec()
                        };
                        Ok(Packet {
                            pcm,
                            frames,
                            flags,
                            device_position,
                            qpc_100ns,
                        })
                    })();
                    self.capture.ReleaseBuffer(frames)?;
                    consume(result?)?;
                    if deadline.is_some_and(|d| Instant::now() >= d)
                        || stop.is_some_and(|s| WaitForSingleObject(s, 0) == WAIT_OBJECT_0)
                    {
                        return Ok(());
                    }
                }
                if exited {
                    return Ok(());
                }
            }
        }
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            if let Some(target) = self.target {
                let _ = CloseHandle(target);
            }
        }
    }
}
