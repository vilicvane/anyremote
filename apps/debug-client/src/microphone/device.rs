use anyhow::{Result, anyhow};
use anyremote_session::{
    AudioSender,
    audio::{AudioPacket, AudioProfile},
};
use anyremote_windows_audio::{Cancellation, Capture, Processing, Source, StopReason};
use anyremote_windows_audio_render::AppEncoder;
use std::{
    ops::ControlFlow,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

pub(super) enum Status {
    Opening,
    Ready,
    Ended(Result<(), String>),
}
pub(super) struct Device {
    permission: Arc<Permission>,
    pub status: Arc<Mutex<Status>>,
    worker: Option<thread::JoinHandle<()>>,
}
pub(crate) struct Uplink {
    pub(crate) connection_id: u64,
    permission: Arc<Permission>,
    live: watch::Receiver<bool>,
    packets: mpsc::Receiver<(Instant, AudioPacket)>,
}
struct Permission {
    device: Cancellation,
    live: watch::Sender<bool>,
    bound: Mutex<bool>,
    changed: Condvar,
}
impl Permission {
    fn stop(&self) {
        {
            let _binding = self.bound.lock().unwrap();
            if !self
                .live
                .send_if_modified(|live| std::mem::replace(live, false))
            {
                return;
            }
            self.changed.notify_all();
        }
        let _ = self.device.cancel();
    }
    fn wait_for_transport(&self) -> bool {
        let guard = self.bound.lock().unwrap();
        let _bound = self
            .changed
            .wait_while(guard, |bound| !*bound && *self.live.borrow())
            .unwrap();
        *self.live.borrow()
    }
}
impl Drop for Uplink {
    fn drop(&mut self) {
        self.permission.stop();
    }
}
impl Uplink {
    pub(crate) async fn send(mut self, mut sender: AudioSender) {
        *self.permission.bound.lock().unwrap() = true;
        self.permission.changed.notify_all();
        // One acknowledgement can take longer than a capture period. Bound
        // in-flight uni-stream packets while preferring low-latency redundant
        // Opus datagrams (`ARO2`) whenever supported.
        let mut writes = tokio::task::JoinSet::new();
        while *self.live.borrow() {
            tokio::select! {
                biased;
                _ = self.live.changed() => break,
                _ = writes.join_next(), if !writes.is_empty() => {}
                packet = self.packets.recv(), if writes.len() < AudioSender::CAPACITY => {
                    let Some((deadline, frame)) = packet else { break };
                    if deadline <= Instant::now() {
                        continue;
                    }
                    if matches!(frame, AudioPacket::Opus { .. })
                        && sender.try_send_datagram(&frame).unwrap_or(false)
                    {
                        continue;
                    }
                    let mut permission = self.live.clone();
                    let started = tokio::select! {
                        biased;
                        _ = permission.changed() => break,
                        result = sender.start_app(&frame, deadline) => result,
                    };
                    let Ok(acknowledgement) = started else { continue };
                    writes.spawn(async move {
                        if !*permission.borrow() {
                            return;
                        }
                        tokio::select! {
                            biased;
                            _ = permission.changed() => {}
                            _ = acknowledgement => {}
                        }
                    });
                }
            }
        }
        writes.shutdown().await;
    }
}
impl Device {
    pub fn open(
        connection_id: u64,
        attachment: u64,
        generation: u64,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(Self, Uplink)> {
        Self::open_with_profile(
            connection_id,
            attachment,
            generation,
            AudioProfile::Pcm,
            None,
            false,
            wake,
        )
    }

    pub fn open_with_profile(
        connection_id: u64,
        attachment: u64,
        generation: u64,
        profile: AudioProfile,
        device_id: Option<String>,
        follow_default_hotswap: bool,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(Self, Uplink)> {
        let (allowed, live) = watch::channel(true);
        let permission = Arc::new(Permission {
            device: Cancellation::new()?,
            live: allowed,
            bound: Mutex::new(false),
            changed: Condvar::new(),
        });
        let (out, packets) = mpsc::channel(8);
        let status = Arc::new(Mutex::new(Status::Opening));
        let observed = status.clone();
        let grant = permission.clone();
        let worker = thread::Builder::new()
            .name("remote-microphone".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    // Network confirmation also pins this uplink to the exact QUIC
                    // connection that granted it. A delayed command on a new link
                    // cannot even open the local capture device.
                    if !grant.wait_for_transport() {
                        return Ok(());
                    }
                    let mut encoder = AppEncoder::new(attachment, generation, profile)?;
                    let mut ready_reported = false;
                    let mut mark_next_discontinuity = false;

                    loop {
                        if !*grant.live.borrow() {
                            return Ok(());
                        }
                        let source = match &device_id {
                            Some(id) => Source::Microphone(id.clone()),
                            None => Source::DefaultMicrophone,
                        };
                        // Use ordinary system microphone processing (`AudioCategory_Other`
                        // on `eConsole`) rather than `AudioCategory_Communications`.
                        // AnyRemote is a generic virtual microphone passthrough (voice
                        // input, browser recording, calls); tagging capture as
                        // Communications falsely triggers client-side Windows auto-ducking
                        // (-80% or mute on other playback streams, including AnyRemote's
                        // own speaker output), whereas any real remote call ducking is
                        // already handled inside the remote Windows session.
                        let mut capture = Capture::open(source, Processing::System)?;
                        if !*grant.live.borrow() {
                            return Ok(());
                        }
                        if !ready_reported {
                            *observed.lock().unwrap() = Status::Ready;
                            ready_reported = true;
                            wake();
                        }
                        let mut error = None;
                        let reason = capture.run(&grant.device, |mut packet| {
                            if !*grant.live.borrow() {
                                return ControlFlow::Break(());
                            }
                            if mark_next_discontinuity {
                                packet.discontinuity = true;
                                mark_next_discontinuity = false;
                            }
                            let now = Instant::now();
                            match encoder.encode(&packet, now) {
                                Ok(frames) => {
                                    let deadline = now + Duration::from_millis(100);
                                    for (_, frame) in frames {
                                        if let Err(mpsc::error::TrySendError::Closed(_)) =
                                            out.try_send((deadline, frame))
                                        {
                                            return ControlFlow::Break(());
                                        }
                                    }
                                }
                                Err(e) => {
                                    error = Some(e);
                                    return ControlFlow::Break(());
                                }
                            }
                            ControlFlow::Continue(())
                        })?;
                        if let Some(error) = error {
                            return Err(error);
                        }
                        if !*grant.live.borrow() {
                            return Ok(());
                        }
                        if follow_default_hotswap
                            && device_id.is_none()
                            && reason == StopReason::DeviceChanged
                        {
                            // Smoothly follow Windows default communications device changes
                            // (e.g. plugging/unplugging a Bluetooth or USB headset).
                            mark_next_discontinuity = true;
                            continue;
                        }
                        return Err(anyhow!("microphone capture ended: {reason:?}"));
                    }
                })();
                grant.stop();
                *observed.lock().unwrap() = Status::Ended(result.map_err(|e| e.to_string()));
                wake();
            })?;
        Ok((
            Self {
                permission: permission.clone(),
                status,
                worker: Some(worker),
            },
            Uplink {
                connection_id,
                permission,
                live,
                packets,
            },
        ))
    }
    pub fn stop(&self) {
        self.permission.stop();
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejected_transport_aborts_without_opening_a_microphone() {
        let (ready, woke) = std::sync::mpsc::channel();
        let (device, uplink) = Device::open(
            4,
            10,
            20,
            Arc::new(move || {
                let _ = ready.send(());
            }),
        )
        .unwrap();
        assert!(matches!(*device.status.lock().unwrap(), Status::Opening));
        assert!(woke.try_recv().is_err());
        drop(uplink);
        woke.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            *device.status.lock().unwrap(),
            Status::Ended(Ok(()))
        ));
    }
}
