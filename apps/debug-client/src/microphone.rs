//! One explicit user microphone grant. Remote ingress must acknowledge its
//! exact generation before the local default communications device is opened.
use crate::{core::ClientCore, network::Outgoing};
use anyhow::{Result, ensure};
use anyremote_session::{Command, ServerEvent};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
mod device;
pub(crate) use device::Uplink;
use device::{Device, Status};
use tokio::sync::mpsc;

struct Session {
    connection: u64,
    attachment: u64,
    generation: Option<u64>,
    start_wire: u64,
    stop_wire: Option<u64>,
    pending: Option<(u64, bool)>,
    wanted: bool,
    ended: bool,
    local: Option<Device>,
    error: Option<String>,
    deadline: Option<Instant>,
}
#[derive(Default)]
pub(crate) struct Microphone {
    session: Option<Session>,
    replies: Vec<(u64, Result<(), String>)>,
}
impl Microphone {
    pub(crate) fn attachment(core: &ClientCore) -> Option<u64> {
        let binding = core.attachment.as_ref()?;
        (core.microphone
            && core.remote_allowed()
            && binding.target.window_id().is_some()
            && core.foreground()
            && !core.input_view_changing()
            && Some(binding.connection_id) == core.connection_id)
            .then_some(core.attached().ok()?)
    }
    pub(crate) fn pending(&self, id: u64) -> bool {
        id != 0
            && self
                .session
                .as_ref()
                .and_then(|s| s.pending)
                .is_some_and(|(pending, _)| pending == id)
    }
    pub(crate) fn enabled(&self) -> bool {
        self.session.as_ref().is_some_and(|s| {
            s.wanted
                && s.local
                    .as_ref()
                    .is_some_and(|d| matches!(*d.status.lock().unwrap(), Status::Ready))
        })
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.session.as_ref()?.deadline
    }
    pub(crate) fn replies(&mut self) -> Vec<(u64, Result<(), String>)> {
        std::mem::take(&mut self.replies)
    }
    pub(crate) fn set(
        &mut self,
        core: &mut ClientCore,
        id: u64,
        connection: u64,
        attachment: u64,
        enabled: bool,
    ) -> Result<()> {
        ensure!(
            core.connection_id == Some(connection) && Self::attachment(core) == Some(attachment),
            "microphone route is unavailable"
        );
        if enabled {
            ensure!(
                self.session.is_none(),
                "another microphone operation is active"
            );
            let now = Instant::now();
            let wire = core.control(0, Command::RequestMicrophone { attachment }, now)?;
            self.session = Some(Session {
                connection,
                attachment,
                generation: None,
                start_wire: wire,
                stop_wire: None,
                pending: Some((id, true)),
                wanted: true,
                ended: false,
                local: None,
                error: None,
                deadline: Some(now + Duration::from_secs(10)),
            });
        } else if let Some(s) = &mut self.session {
            ensure!(
                s.attachment == attachment && s.connection == connection && s.wanted,
                "microphone route changed"
            );
            if let Some((earlier, _)) = s.pending.take() {
                self.replies
                    .push((earlier, Err("microphone activation cancelled".into())))
            }
            s.wanted = false;
            s.pending = Some((id, false));
            s.deadline = Some(Instant::now() + Duration::from_secs(10));
            if let Some(device) = &s.local {
                device.stop()
            }
        } else {
            self.replies.push((id, Ok(())));
        }
        Ok(())
    }
    pub(crate) fn server(&mut self, event: &ServerEvent) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        match event {
            ServerEvent::MicrophoneStarted {
                request_id,
                attachment,
                generation,
            } if s.start_wire == request_id.get()
                && s.attachment == *attachment
                && s.generation.is_none() =>
            {
                s.generation = Some(*generation)
            }
            ServerEvent::MicrophoneStopped {
                attachment,
                generation,
                reason,
                ..
            } if s.attachment == *attachment && s.generation == Some(*generation) => {
                s.wanted = false;
                s.ended = true;
                if let Some(reason) = reason {
                    s.error = Some(reason.message.clone());
                }
            }
            ServerEvent::Error {
                request_id, error, ..
            } if s.start_wire == request_id.get() || s.stop_wire == Some(request_id.get()) => {
                s.error = Some(error.message.clone());
                s.wanted = false;
                s.ended = true;
            }
            _ => {}
        }
    }
    pub(crate) fn tick(
        &mut self,
        core: &mut ClientCore,
        network: &mpsc::Sender<Outgoing>,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        let Some(s) = self.session.as_mut() else {
            return Ok(());
        };
        if core.connection_id != Some(s.connection) || !core.remote_allowed() {
            s.wanted = false;
            s.ended = true;
            s.error
                .get_or_insert_with(|| "microphone authorization ended".into());
        } else if Self::attachment(core) != Some(s.attachment) {
            s.wanted = false;
            s.error
                .get_or_insert_with(|| "microphone selection changed".into());
        }
        if s.deadline.is_some_and(|t| Instant::now() >= t) {
            s.wanted = false;
            s.error
                .get_or_insert_with(|| "microphone operation timed out".into());
            s.deadline = None;
            // Keep any unresolved remote ownership until its late reply or
            // attachment retirement. Stop the device without disturbing video.
            if let Some((id, _)) = s.pending.take() {
                self.replies
                    .push((id, Err("microphone operation timed out".into())));
            }
        }
        if let Some(generation) = s.generation
            && s.wanted
            && !s.ended
            && s.local.is_none()
        {
            match Device::open(s.connection, s.attachment, generation, wake.clone()) {
                Ok((device, uplink)) => {
                    s.local = Some(device);
                    if network.try_send(Outgoing::Microphone(uplink)).is_err() {
                        s.wanted = false;
                        s.error = Some("microphone sender unavailable".into());
                    }
                }
                Err(error) => {
                    s.wanted = false;
                    s.error = Some(error.to_string());
                }
            }
        }
        if let Some(device) = &s.local {
            if !s.wanted {
                device.stop();
            }
            let finished = {
                let status = device.status.lock().unwrap();
                match &*status {
                    Status::Ready if s.wanted => {
                        if let Some((id, true)) = s.pending {
                            self.replies.push((id, Ok(())));
                            s.pending = None;
                            s.deadline = None;
                        }
                        false
                    }
                    Status::Ended(result) => {
                        if let Err(error) = result {
                            s.error.get_or_insert_with(|| error.clone());
                        }
                        s.wanted = false;
                        true
                    }
                    _ => false,
                }
            };
            if finished {
                s.local.take();
            }
        }
        if !s.wanted
            && !s.ended
            && let Some(generation) = s.generation
            && s.stop_wire.is_none()
        {
            s.stop_wire = Some(core.control(
                0,
                Command::StopMicrophone {
                    attachment: s.attachment,
                    generation,
                },
                Instant::now(),
            )?);
            s.deadline = Some(Instant::now() + Duration::from_secs(10));
        }
        if s.ended && s.local.is_none() {
            if let Some((id, enabled)) = s.pending {
                let result = match s.error.take() {
                    Some(error) => Err(error),
                    None if enabled => Err("microphone stopped before capture started".into()),
                    None => Ok(()),
                };
                self.replies.push((id, result));
            }
            self.session = None;
        }
        Ok(())
    }
}
