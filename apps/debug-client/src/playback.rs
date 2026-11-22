//! The network decodes the negotiated profile for one authorized native output. The
//! viewer thread owns control requests. WASAPI open, reset and teardown never
//! run on either of those threads.
use crate::core::ClientCore;
use anyhow::Result;
use anyremote_session::{
    Command, ServerEvent,
    audio::{AudioPacket, AudioProfile},
};
use anyremote_windows_audio_render::{AppDecoder, Endpoint, Playback};
use std::{
    io::Write,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Instant,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Binding {
    attachment: u64,
    generation: u64,
}

struct Stream {
    binding: Binding,
    output: Playback,
    profile: AudioProfile,
    decoder: Mutex<AppDecoder>,
    wake: Arc<dyn Fn() + Send + Sync>,
    error: Mutex<Option<String>>,
}

#[derive(Default)]
struct NativeState {
    active: Option<Arc<Stream>>,
    exit: bool,
}
#[derive(Default)]
struct Shared {
    state: Mutex<NativeState>,
    changed: Condvar,
}

#[derive(Clone, Default)]
pub(crate) struct Receiver(Arc<Shared>);

impl Receiver {
    pub(crate) fn packet(&self, frame: AudioPacket) {
        let stream = self.0.state.lock().unwrap().active.clone();
        let Some(stream) = stream.filter(|s| {
            s.binding.attachment == frame.header().attachment
                && s.binding.generation == frame.header().generation
        }) else {
            return;
        };
        match stream.decoder.lock().unwrap().decode(frame) {
            Ok(Some(pcm)) => {
                let _ = stream.output.push(&pcm);
            }
            Ok(None) => {}
            Err(error) => {
                let _ = stream.output.stop();
                let mut failure = stream.error.lock().unwrap();
                if failure.is_none() {
                    *failure = Some(error.to_string());
                    drop(failure);
                    (stream.wake)();
                }
            }
        }
    }
    pub(crate) fn clear(&self) {
        self.replace(None);
    }
    fn replace(&self, next: Option<Arc<Stream>>) {
        let mut state = self.0.state.lock().unwrap();
        if let Some(previous) = state.active.take() {
            let _ = previous.output.stop();
        }
        state.active = next;
        drop(state);
        self.0.changed.notify_one();
    }
    fn worker(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        let mut previous: Option<Arc<Stream>> = None;
        loop {
            let state = self.0.state.lock().unwrap();
            let state = self
                .0
                .changed
                .wait_while(state, |s| {
                    !s.exit
                        && s.active.as_ref().is_none_or(|next| {
                            previous.as_ref().is_some_and(|old| Arc::ptr_eq(old, next))
                        })
                })
                .unwrap();
            if state.exit {
                break;
            }
            let stream = state
                .active
                .as_ref()
                .expect("worker woke for a new stream")
                .clone();
            drop(state);
            if let Err(error) = stream.output.run(Endpoint::DefaultSpeaker, || {}) {
                stream.error.lock().unwrap().replace(format!("{error:#}"));
                wake();
            }
            previous = Some(stream);
        }
    }
}

pub(crate) struct Output {
    receiver: Receiver,
    worker: Option<thread::JoinHandle<()>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    target: Option<(u64, u64)>,
    request: Option<(u64, AudioProfile)>,
    binding: Option<Binding>,
    retired: Option<Binding>,
    failure: Option<String>,
}

impl Output {
    pub(crate) fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            receiver: Receiver::default(),
            worker: None,
            wake,
            target: None,
            request: None,
            binding: None,
            retired: None,
            failure: None,
        }
    }
    pub(crate) fn receiver(&self) -> Receiver {
        self.receiver.clone()
    }
    pub(crate) fn diagnostic(&self) -> serde_json::Value {
        let state = self.receiver.0.state.lock().unwrap();
        let Some(stream) = &state.active else {
            return serde_json::Value::Null;
        };
        serde_json::json!({
            "attachment":stream.binding.attachment, "generation":stream.binding.generation,
            "profile": stream.profile, "last_sequence":stream.decoder.lock().unwrap().sequence(), "rendered_frames":stream.output.rendered_frames()
        })
    }

    pub(crate) fn sync(&mut self, core: &mut ClientCore) -> Result<()> {
        let target = core
            .attachment
            .as_ref()
            .filter(|a| {
                core.app_audio
                    && core.remote_allowed()
                    && !core.switching.busy()
                    && a.target.window_id().is_some()
            })
            .and_then(|a| core.connection_id.map(|conn| (conn, a.id)));
        if self.target != target {
            self.receiver.clear();
            self.request = None;
            if self
                .target
                .is_some_and(|(conn, _)| core.connected() && Some(conn) == core.connection_id)
            {
                self.retired = self.binding.take().or(self.retired.take());
            } else {
                self.binding = None;
                self.retired = None;
            }
            self.failure = None;
            self.target = target;
            if let Some((_, attachment)) = target {
                let profile = if core.app_audio_opus10 {
                    AudioProfile::Opus10
                } else {
                    AudioProfile::Pcm
                };
                self.request = Some((
                    core.control(
                        0,
                        Command::StartAppAudio {
                            attachment,
                            profile,
                        },
                        Instant::now(),
                    )?,
                    profile,
                ));
            }
        }
        if let Some(Binding {
            attachment,
            generation,
        }) = self.retired.take()
            && core.connected()
        {
            core.control(
                0,
                Command::StopAppAudio {
                    attachment,
                    generation,
                },
                Instant::now(),
            )?;
        }
        let error = self.failure.take().or_else(|| {
            self.receiver
                .0
                .state
                .lock()
                .unwrap()
                .active
                .as_ref()
                .and_then(|stream| stream.error.lock().unwrap().take())
        });
        if let Some(error) = error {
            self.receiver.clear();
            if let Some(Binding {
                attachment,
                generation,
            }) = self.binding.take()
            {
                core.control(
                    0,
                    Command::StopAppAudio {
                        attachment,
                        generation,
                    },
                    Instant::now(),
                )?;
            }
            let _ = writeln!(std::io::stderr().lock(), "Remote audio stopped: {error}");
        }
        Ok(())
    }
    pub(crate) fn server(&mut self, event: &ServerEvent) {
        match event {
            ServerEvent::AppAudioStarted {
                request_id,
                attachment,
                generation,
                profile,
            } if self.request.is_some_and(|(id, _)| id == request_id.get())
                && self.target.is_some_and(|(_, id)| id == *attachment) =>
            {
                let (_, requested) = self.request.take().expect("matched pending audio request");
                let binding = Binding {
                    attachment: *attachment,
                    generation: *generation,
                };
                self.binding = Some(binding);
                if requested != *profile {
                    self.failure = Some("Host confirmed a different APP audio profile".into());
                } else if let Err(error) = self.start(binding, *profile) {
                    self.failure = Some(error.to_string());
                }
            }
            ServerEvent::AppAudioStopped {
                attachment,
                generation,
                ..
            } if self.binding
                == Some(Binding {
                    attachment: *attachment,
                    generation: *generation,
                }) =>
            {
                self.receiver.clear();
                self.binding = None;
            }
            ServerEvent::AppAudioStarted {
                attachment,
                generation,
                ..
            } => {
                // A grant can finish opening after the user selected another
                // retained APP. Release its exact source generation remotely.
                let stale = Binding {
                    attachment: *attachment,
                    generation: *generation,
                };
                if self.binding != Some(stale) {
                    self.retired = Some(stale);
                }
            }
            ServerEvent::Error {
                request_id, error, ..
            } if self.request.is_some_and(|(id, _)| id == request_id.get()) => {
                self.request = None;
                self.failure = Some(error.message.clone());
            }
            _ => {}
        }
    }
    fn start(&mut self, binding: Binding, profile: AudioProfile) -> Result<()> {
        let decoder = AppDecoder::new(binding.attachment, binding.generation, profile)?;
        let output = Playback::new()?;
        if self.worker.is_none() {
            let sink = self.receiver.clone();
            let wake = self.wake.clone();
            self.worker = Some(
                thread::Builder::new()
                    .name("remote-audio-output".into())
                    .spawn(move || sink.worker(wake))?,
            );
        }
        self.receiver.replace(Some(Arc::new(Stream {
            binding,
            output,
            profile,
            decoder: Mutex::new(decoder),
            wake: self.wake.clone(),
            error: Default::default(),
        })));
        Ok(())
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        self.receiver.clear();
        self.receiver.0.state.lock().unwrap().exit = true;
        self.receiver.0.changed.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::RequestId;

    #[test]
    fn mismatched_negotiation_never_opens_a_native_device() {
        let mut output = Output::new(Arc::new(|| {}));
        output.target = Some((1, 3));
        output.request = Some((9, AudioProfile::Opus10));
        output.server(&ServerEvent::AppAudioStarted {
            request_id: RequestId::new(9).unwrap(),
            attachment: 3,
            generation: 8,
            profile: AudioProfile::Pcm,
        });
        assert!(output.failure.is_some());
        assert!(output.worker.is_none());
        assert!(output.diagnostic().is_null());
        assert!(
            output
                .binding
                .is_some_and(|binding| binding.generation == 8)
        );
    }
}
