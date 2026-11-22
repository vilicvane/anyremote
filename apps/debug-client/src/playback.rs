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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// The Host owns one native capture per connection. Its terminal event is the
/// release barrier, including when the selected attachment changed during Start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Idle,
    Starting {
        attachment: u64,
        request: u64,
        profile: AudioProfile,
    },
    Active(Binding),
    Stopping {
        binding: Binding,
        request: u64,
    },
}

pub(crate) struct Output {
    receiver: Receiver,
    worker: Option<thread::JoinHandle<()>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    connection: Option<u64>,
    target: Option<u64>,
    /// One Start per uninterrupted selection. Only sending Start sets this;
    /// leaving the selection clears it even if the same attachment returns.
    requested_for_selection: bool,
    route: Route,
    render_error: Option<String>,
}

impl Output {
    pub(crate) fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            receiver: Receiver::default(),
            worker: None,
            wake,
            connection: None,
            target: None,
            requested_for_selection: false,
            route: Route::Idle,
            render_error: None,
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
        let connection = core.connection_id.filter(|_| core.connected());
        if self.connection != connection {
            self.receiver.clear();
            self.connection = connection;
            self.target = None;
            self.requested_for_selection = false;
            self.route = Route::Idle;
            self.render_error = None;
        }
        let Some(connection) = connection else {
            return Ok(());
        };
        let target = core
            .attachment
            .as_ref()
            .filter(|a| {
                a.connection_id == connection
                    && core.app_audio
                    && core.remote_allowed()
                    && !core.switching.busy()
                    && !core.input_view_changing()
                    && a.target.window_id().is_some()
            })
            .map(|a| a.id);
        if self.target != target {
            // Local playback stops immediately, even if the source is still
            // opening or the next selection changes again before it stops.
            self.receiver.clear();
            self.target = target;
            self.requested_for_selection = false;
        }

        match self.route {
            Route::Idle if !self.requested_for_selection => {
                if let Some(attachment) = self.target {
                    let profile = if core.app_audio_opus10 {
                        AudioProfile::Opus10
                    } else {
                        AudioProfile::Pcm
                    };
                    let request = core.control(
                        0,
                        Command::StartAppAudio {
                            attachment,
                            profile,
                        },
                        Instant::now(),
                    )?;
                    self.route = Route::Starting {
                        attachment,
                        request,
                        profile,
                    };
                    self.requested_for_selection = true;
                }
            }
            Route::Active(binding) => {
                let error = self.render_error.take().or_else(|| {
                    self.receiver
                        .0
                        .state
                        .lock()
                        .unwrap()
                        .active
                        .as_ref()
                        .and_then(|stream| stream.error.lock().unwrap().take())
                });
                if !self.requested_for_selection || error.is_some() {
                    self.receiver.clear();
                    if let Some(error) = error {
                        let _ = writeln!(std::io::stderr().lock(), "Remote audio stopped: {error}");
                    }
                    let request = core.control(
                        0,
                        Command::StopAppAudio {
                            attachment: binding.attachment,
                            generation: binding.generation,
                        },
                        Instant::now(),
                    )?;
                    self.route = Route::Stopping { binding, request };
                }
            }
            _ => {}
        }
        Ok(())
    }
    pub(crate) fn server(&mut self, event: &ServerEvent) {
        match (self.route, event) {
            (
                Route::Starting {
                    attachment: original,
                    request,
                    profile: requested,
                },
                ServerEvent::AppAudioStarted {
                    request_id,
                    attachment,
                    generation,
                    profile,
                },
            ) if request == request_id.get() && original == *attachment => {
                let binding = Binding {
                    attachment: *attachment,
                    generation: *generation,
                };
                self.route = Route::Active(binding);
                if self.requested_for_selection {
                    if requested != *profile {
                        self.render_error =
                            Some("Host confirmed a different APP audio profile".into());
                    } else if let Err(error) = self.start(binding, *profile) {
                        self.render_error = Some(error.to_string());
                    }
                }
            }
            (
                route,
                ServerEvent::AppAudioStopped {
                    request_id,
                    attachment,
                    generation,
                    reason,
                },
            ) => {
                let binding = Binding {
                    attachment: *attachment,
                    generation: *generation,
                };
                let released = match route {
                    Route::Active(active) => active == binding && request_id.is_none(),
                    Route::Stopping {
                        binding: active,
                        request,
                    } => active == binding && request_id.is_none_or(|id| id.get() == request),
                    _ => false,
                };
                if released {
                    self.receiver.clear();
                    self.render_error = None;
                    self.route = Route::Idle;
                    if let Some(reason) = reason {
                        let _ = writeln!(
                            std::io::stderr().lock(),
                            "Remote audio stopped: {}",
                            reason.message
                        );
                    }
                }
            }
            (
                Route::Starting {
                    attachment: original,
                    request,
                    ..
                },
                ServerEvent::Error {
                    request_id,
                    attachment,
                    error,
                },
            ) if request == request_id.get() && attachment.is_none_or(|a| a == original) => {
                self.route = Route::Idle;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Remote audio start failed: {}",
                    error.message
                );
            }
            (
                Route::Stopping { binding, request },
                ServerEvent::Error {
                    request_id,
                    attachment,
                    error,
                },
            ) if request == request_id.get()
                && attachment.is_none_or(|a| a == binding.attachment) =>
            {
                // An error cannot confirm that native capture has exited. A
                // subsequent unsolicited terminal event for this binding can.
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Remote audio stop unconfirmed: {}",
                    error.message
                );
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
#[path = "playback_tests.rs"]
mod tests;
