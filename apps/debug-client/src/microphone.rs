//! Explicit user microphone grants and demand-driven session microphone passthrough.
use crate::{core::ClientCore, network::Outgoing};
use anyhow::{Result, ensure};
use anyremote_session::{
    Command, ServerEvent,
    audio::{AudioProfile, SESSION_MICROPHONE_ATTACHMENT},
};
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

struct SessionMicRun {
    connection: u64,
    generation: Option<u64>,
    profile: AudioProfile,
    start_wire: u64,
    stop_wire: Option<u64>,
    wanted: bool,
    ended: bool,
    device_id_opened: Option<String>,
    local: Option<Device>,
    error: Option<String>,
    deadline: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Microphone {
    session: Option<Session>,
    replies: Vec<(u64, Result<(), String>)>,
    // Demand-driven session-scoped passthrough state:
    session_allowed: bool,
    session_device_id: Option<String>,
    remote_demanding: bool,
    session_failed_for_demand: bool,
    session_error: Option<String>,
    session_mic: Option<SessionMicRun>,
}
impl Microphone {
    pub(crate) fn attachment(core: &ClientCore) -> Option<u64> {
        let binding = core.attachment.as_ref()?;
        (core.microphone
            && !core.microphone_session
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
    pub(crate) fn configure_session(&mut self, allowed: bool, device_id: Option<String>) {
        let device_changed = self.session_device_id != device_id;
        let allowed_changed = self.session_allowed != allowed;
        self.session_allowed = allowed;
        self.session_device_id = device_id;
        if allowed_changed || device_changed {
            self.session_failed_for_demand = false;
            self.session_error = None;
        }
        if let Some(run) = &mut self.session_mic
            && (!allowed || device_changed)
        {
            run.wanted = false;
            if let Some(dev) = &run.local {
                dev.stop();
            }
        }
    }
    pub(crate) fn session_demanded(&self) -> bool {
        self.remote_demanding
    }
    pub(crate) fn session_capturing(&self) -> bool {
        self.session_mic.as_ref().is_some_and(|run| {
            run.wanted
                && run
                    .local
                    .as_ref()
                    .is_some_and(|d| matches!(*d.status.lock().unwrap(), Status::Ready))
        })
    }
    pub(crate) fn session_error(&self) -> Option<String> {
        self.session_error.clone()
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let a = self.session.as_ref().and_then(|s| s.deadline);
        let b = self.session_mic.as_ref().and_then(|s| s.deadline);
        match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        }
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
        match event {
            ServerEvent::MicrophoneDemand { active } => {
                self.remote_demanding = *active;
                if *active {
                    self.session_failed_for_demand = false;
                    self.session_error = None;
                }
                return;
            }
            ServerEvent::SessionMicrophoneStarted {
                request_id,
                generation,
                profile,
            } => {
                if let Some(run) = self.session_mic.as_mut()
                    && run.start_wire == request_id.get()
                    && run.generation.is_none()
                {
                    run.generation = Some(*generation);
                    run.profile = *profile;
                    run.deadline = None;
                }
                return;
            }
            ServerEvent::SessionMicrophoneStopped {
                generation, reason, ..
            } => {
                if let Some(run) = self.session_mic.as_mut()
                    && run.generation == Some(*generation)
                {
                    run.wanted = false;
                    run.ended = true;
                    if let Some(reason) = reason {
                        run.error = Some(reason.message.clone());
                    }
                }
                return;
            }
            ServerEvent::Error {
                request_id, error, ..
            } => {
                if let Some(run) = self.session_mic.as_mut()
                    && (run.start_wire == request_id.get()
                        || run.stop_wire == Some(request_id.get()))
                {
                    run.error = Some(error.message.clone());
                    run.wanted = false;
                    run.ended = true;
                    return;
                }
            }
            _ => {}
        }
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
        self.tick_legacy(core, network, wake)?;
        self.tick_session(core, network, wake)
    }

    fn tick_session(
        &mut self,
        core: &mut ClientCore,
        network: &mpsc::Sender<Outgoing>,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        if core.connection_id.is_none() || !core.remote_allowed() || !core.microphone_session {
            self.remote_demanding = false;
            self.session_failed_for_demand = false;
            self.session_error = None;
            if let Some(run) = &mut self.session_mic {
                run.wanted = false;
                run.ended = true;
                if let Some(dev) = &run.local {
                    dev.stop();
                }
            }
        }

        let want = core.microphone_session
            && core.remote_allowed()
            && self.session_allowed
            && self.remote_demanding
            && !self.session_failed_for_demand
            && core.connection_id.is_some();

        if let Some(run) = self.session_mic.as_mut() {
            if core.connection_id != Some(run.connection) || !core.remote_allowed() {
                run.wanted = false;
                run.ended = true;
            } else if !want || run.device_id_opened != self.session_device_id {
                run.wanted = false;
            }

            if run.deadline.is_some_and(|t| Instant::now() >= t) {
                run.wanted = false;
                run.ended = true;
                run.deadline = None;
                run.error
                    .get_or_insert_with(|| "microphone operation timed out".into());
            }

            if let Some(generation) = run.generation
                && run.wanted
                && !run.ended
                && run.local.is_none()
            {
                let selected = self.session_device_id.clone();
                match Device::open_with_profile(
                    run.connection,
                    SESSION_MICROPHONE_ATTACHMENT,
                    generation,
                    run.profile,
                    selected.clone(),
                    true,
                    wake.clone(),
                ) {
                    Ok((device, uplink)) => {
                        run.device_id_opened = selected;
                        run.local = Some(device);
                        if network.try_send(Outgoing::Microphone(uplink)).is_err() {
                            run.wanted = false;
                            run.error = Some("microphone sender unavailable".into());
                            crate::log_diagnostic(
                                "session mic uplink rejected: network channel full or closed",
                            );
                        } else {
                            crate::log_diagnostic(&format!(
                                "session mic capture opening: conn={} gen={generation} profile={:?}",
                                run.connection, run.profile
                            ));
                        }
                    }
                    Err(error) => {
                        crate::log_diagnostic(&format!("session mic open failed: {error}"));
                        run.wanted = false;
                        run.error = Some(error.to_string());
                        self.session_failed_for_demand = true;
                        self.session_error = Some(error.to_string());
                    }
                }
            }

            if let Some(device) = &run.local {
                if !run.wanted {
                    device.stop();
                }
                let finished = {
                    let status = device.status.lock().unwrap();
                    match &*status {
                        Status::Ready if run.wanted => {
                            self.session_error = None;
                            false
                        }
                        Status::Ended(result) => {
                            if let Err(error) = result {
                                crate::log_diagnostic(&format!(
                                    "session mic capture ended with error: {error}"
                                ));
                                run.error.get_or_insert_with(|| error.clone());
                                if self.remote_demanding && self.session_allowed {
                                    self.session_failed_for_demand = true;
                                    self.session_error = Some(error.clone());
                                }
                            }
                            run.wanted = false;
                            true
                        }
                        _ => false,
                    }
                };
                if finished {
                    run.local.take();
                }
            }

            if !run.wanted
                && !run.ended
                && let Some(generation) = run.generation
                && run.stop_wire.is_none()
            {
                run.stop_wire = Some(core.control(
                    0,
                    Command::StopSessionMicrophone { generation },
                    Instant::now(),
                )?);
                run.deadline = Some(Instant::now() + Duration::from_secs(10));
            }

            if run.ended && run.local.is_none() {
                if let Some(err) = run.error.take()
                    && self.remote_demanding
                    && self.session_allowed
                {
                    self.session_failed_for_demand = true;
                    self.session_error = Some(err);
                }
                self.session_mic = None;
            }
        }

        if want
            && !self.session_failed_for_demand
            && self.session_mic.is_none()
            && let Some(connection) = core.connection_id
        {
            let now = Instant::now();
            let wire = core.control(
                0,
                Command::StartSessionMicrophone {
                    profile: AudioProfile::Opus10,
                },
                now,
            )?;
            self.session_mic = Some(SessionMicRun {
                connection,
                generation: None,
                profile: AudioProfile::Opus10,
                start_wire: wire,
                stop_wire: None,
                wanted: true,
                ended: false,
                device_id_opened: self.session_device_id.clone(),
                local: None,
                error: None,
                deadline: Some(now + Duration::from_secs(10)),
            });
        }
        Ok(())
    }

    fn tick_legacy(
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
