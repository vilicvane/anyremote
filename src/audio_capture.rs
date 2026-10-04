//! Process-tree WASAPI capture. The caller owns the MTA and stop deadline.
//! Capture is independent of a render endpoint; applications may still need one.
#![allow(dead_code)]
use anyhow::{Context, Result, ensure};
use std::{
    mem::{ManuallyDrop, size_of},
    sync::{Mutex, mpsc},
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
    core::{Interface, Ref, implement},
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
    target: HANDLE,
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
                target,
            })
        })();
        if result.is_err() {
            unsafe {
                let _ = CloseHandle(target);
            }
        }
        result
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
                let mut handles = vec![self.target, self.ready.handle()];
                if let Some(stop) = stop {
                    handles.insert(0, stop);
                }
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
                let target_index = u32::from(stop.is_some());
                let exited = wait.0 == WAIT_OBJECT_0.0 + target_index;
                ensure!(
                    exited || wait.0 == WAIT_OBJECT_0.0 + target_index + 1,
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
            let _ = CloseHandle(self.target);
        }
    }
}
