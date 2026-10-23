//! Platform-neutral protocol orchestration. All native and network effects are
//! returned to the GUI-thread adapter; attachment identity lives only here.
// Linux builds these private state modules for tests without their Windows adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use crate::{
    attachment_switch::{AttachmentSwitch, Plan, Selection, Step},
    input_state::{FocusRecovery, InputState},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    AppInfo, Attachment, CleanupResult, Command, ControlRequest, InputCommand, InputOutcome,
    InputRequest, LauncherInfo, LeaseState, RequestId, ServerEvent, TextCommand, WindowInfo,
    WindowsSessionInfo,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
mod authority;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Connection {
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
}

pub(crate) enum Effect {
    Control(ControlRequest),
    Input(InputRequest),
    Connect(u64),
    Disconnect(u64),
    ClearVideo { queue: bool },
    SelectWindow(u64),
    WindowsChanged,
    Log(Value),
}

struct Pending {
    ids: Vec<u64>,
    epoch: Option<u64>,
    release: bool,
    reset: bool,
    started: Instant,
}

#[derive(Clone, Copy)]
struct ResumeAfterCleanup {
    /// Host epoch that was cleaned. Repeated observations of this same epoch
    /// can tighten the mapping floor after the local sender has been invalidated.
    epoch: u64,
    mapping: u64,
    deadline: Instant,
    intent: ResumeIntent,
}

#[derive(Clone, Copy)]
enum ResumeIntent {
    Viewer,
    Focus(FocusRecovery),
}

struct TextObservation {
    attachment: u64,
    generation: u64,
    cleanup: Option<CleanupResult>,
}

pub(crate) struct ClientCore {
    pub connection: Connection,
    session: Option<u64>,
    pub attachment: Option<Attachment>,
    pub switching: AttachmentSwitch,
    remembered: Option<u64>,
    resume_after_cleanup: Option<ResumeAfterCleanup>,
    /// Highest control or presented mapping observed for the current attachment;
    /// this is only a recovery floor, never an input authorization snapshot.
    observed_mapping: u64,
    text_observation: Option<TextObservation>,
    lease: LeaseState,
    wire: u64,
    pending: HashMap<u64, Pending>,
    pub input: InputState,
    pub windows: Vec<WindowInfo>,
    pub apps: Vec<AppInfo>,
    pub launchers: Vec<LauncherInfo>,
    authority: authority::Authority,
    effects: Vec<Effect>,
}

impl ClientCore {
    pub fn new(remembered: Option<u64>) -> Self {
        Self {
            connection: Connection::Disconnected,
            session: None,
            attachment: None,
            switching: AttachmentSwitch::default(),
            remembered,
            resume_after_cleanup: None,
            observed_mapping: 0,
            text_observation: None,
            lease: LeaseState::Available,
            wire: 0,
            pending: HashMap::new(),
            input: InputState::default(),
            windows: Vec::new(),
            apps: Vec::new(),
            launchers: Vec::new(),
            authority: authority::Authority::default(),
            effects: Vec::new(),
        }
    }
    pub fn connected(&self) -> bool {
        self.connection == Connection::Connected
    }
    pub fn remote_allowed(&self) -> bool {
        self.connected() && self.authority.allowed()
    }
    pub fn windows_session(&self) -> Option<&WindowsSessionInfo> {
        self.authority.status.as_ref()
    }
    fn require_remote(&self) -> Result<()> {
        ensure!(
            self.remote_allowed(),
            "Windows session does not permit remote control; local authorization is required"
        );
        Ok(())
    }
    fn revoke_intent(&mut self) -> Result<()> {
        self.invalidate()?;
        self.remembered = None;
        self.cancel_selection("session_unavailable", "Windows session authority changed");
        self.effects.push(Effect::ClearVideo { queue: true });
        Ok(())
    }
    pub fn return_local(&mut self, id: u64, expected_revision: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        ensure!(
            self.windows_session()
                .is_some_and(|s| s.revision == expected_revision),
            "Windows session revision changed; query it before returning local"
        );
        self.revoke_intent()?;
        let wire = self.control(id, Command::ReturnLocal { expected_revision }, now)?;
        self.authority.requested_return(wire);
        Ok(())
    }
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }
    fn log(&mut self, value: Value) {
        self.effects.push(Effect::Log(value));
    }
    fn error(&mut self, id: u64, code: &str, message: impl std::fmt::Display) {
        self.log(json!({"event":"error","id":id,"code":code,"message":message.to_string()}));
    }
    pub fn duplicate(&self, id: u64) -> bool {
        id != 0
            && (self.pending.values().any(|p| p.ids.contains(&id))
                || self.input.contains_id(id)
                || self.switching.desired().is_some_and(|s| s.id == id))
    }
    pub fn attached(&self) -> Result<u64> {
        ensure!(!self.switching.busy(), "window switch is in progress");
        self.attachment
            .as_ref()
            .map(|a| a.id)
            .context("no active attachment")
    }
    pub fn foreground(&self) -> bool {
        self.windows.iter().any(|w| {
            w.foreground
                && crate::window_catalog::root(&self.windows, w.window_id)
                    .is_some_and(|root| Some(root) == self.attachment.as_ref().map(|a| a.window_id))
        })
    }
    fn next_id(&mut self, ids: Vec<u64>, epoch: Option<u64>, now: Instant) -> Result<RequestId> {
        ensure!(self.connected(), "not connected");
        if self.pending.len() >= 256 {
            self.disconnect(0)?;
            anyhow::bail!("request queue overflow; closing connection for input cleanup");
        }
        self.wire = self
            .wire
            .checked_add(1)
            .context("wire request ID exhausted")?;
        self.pending.insert(
            self.wire,
            Pending {
                ids,
                epoch,
                release: false,
                reset: false,
                started: now,
            },
        );
        Ok(RequestId::new(self.wire).expect("incremented from zero"))
    }
    pub fn control(&mut self, id: u64, command: Command, now: Instant) -> Result<u64> {
        ControlRequest {
            id: RequestId::new(1).expect("nonzero"),
            command: command.clone(),
        }
        .validate()?;
        if matches!(
            command,
            Command::Attach { .. }
                | Command::Activate { .. }
                | Command::Resize { .. }
                | Command::LaunchApp { .. }
                | Command::CloseApp { .. }
        ) {
            self.require_remote()?;
        }
        let wire = self.next_id(vec![id], None, now)?;
        self.log(json!({"event":"send_control","id":id,"wire_id":wire,"command":command}));
        self.effects
            .push(Effect::Control(ControlRequest { id: wire, command }));
        Ok(wire.get())
    }
    pub fn send_input(&mut self, ids: Vec<u64>, command: InputCommand, now: Instant) -> Result<()> {
        if !matches!(
            command,
            InputCommand::Release
                | InputCommand::Text {
                    command: TextCommand::Close { .. },
                    ..
                }
        ) {
            self.require_remote()?;
        }
        let attachment = self.attached()?;
        let wire = self.next_id(ids, Some(self.input.epoch()), now)?;
        let pending = self
            .pending
            .get_mut(&wire.get())
            .expect("request registered");
        pending.release = matches!(command, InputCommand::Release);
        pending.reset = matches!(&command, InputCommand::Keyboard { events, .. }
            if matches!(events.as_slice(), [anyremote_session::KeyboardEvent::KeyboardReset { .. }]));
        self.log(
            json!({"event":"send_input","wire_id":wire,"attachment":attachment,"command":command.diagnostic()}),
        );
        self.effects.push(Effect::Input(InputRequest {
            id: wire,
            attachment,
            command,
        }));
        Ok(())
    }
    /// Explicit debug text requests have their own terminal replies. They do
    /// not create keyboard transitions, infer composition IDs, or replay text.
    pub fn text(&mut self, id: u64, command: TextCommand, now: Instant) -> Result<()> {
        command.validate()?;
        ensure!(self.input.epoch() != 0, "text requires an input epoch");
        ensure!(
            matches!(command, TextCommand::Close { .. }) || self.input.synchronized(),
            "text requires synchronized input"
        );
        self.send_input(
            vec![id],
            InputCommand::Text {
                epoch: self.input.epoch(),
                command,
            },
            now,
        )
    }
    pub fn invalidate(&mut self) -> Result<anyremote_input::KeyboardEvent> {
        self.resume_after_cleanup = None;
        let (reset, cancelled) = self.input.invalidate()?;
        for id in cancelled {
            self.error(id, "input_reset", "queued input invalidated by reset");
        }
        Ok(reset)
    }
    pub fn release(&mut self, now: Instant) -> Result<()> {
        self.invalidate()?;
        if self.attachment.is_some() && !self.switching.busy() && self.connected() {
            self.send_input(vec![0], InputCommand::Release, now)?;
        }
        Ok(())
    }
    pub fn reset_input(&mut self, id: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        self.attached()?;
        let reset = self.invalidate()?;
        self.input.queue_reset(reset, id);
        self.flush_keys(now)
    }

    /// Resume after proven cleanup and a fresh presented mapping. Membership
    /// changes require local focus; a rejected activation reset carries its own
    /// one-shot explicit focus intent, including for the stdio debug interface.
    pub fn resume_input(
        &mut self,
        header: Option<&anyremote_session::media::VideoHeader>,
        now: Instant,
    ) -> Result<()> {
        if let Some(header) = header
            && self
                .attachment
                .as_ref()
                .is_some_and(|a| a.id == header.attachment)
        {
            self.observed_mapping = self.observed_mapping.max(header.mapping_id);
        }
        let Some(resume) = self.resume_after_cleanup else {
            return Ok(());
        };
        if now >= resume.deadline
            || matches!(resume.intent, ResumeIntent::Viewer) && !self.input.focused()
            || !self.remote_allowed()
            || self.switching.busy()
        {
            if now >= resume.deadline && matches!(resume.intent, ResumeIntent::Focus(_)) {
                self.error(0, "focus_recovery_timeout", "focus reset recovery did not receive a fresh foreground mapping before its deadline");
            }
            self.resume_after_cleanup = None;
            return Ok(());
        }
        let Some(attachment) = self.attachment.as_ref() else {
            return Ok(());
        };
        let Some(header) = header.filter(|header| header.attachment == attachment.id) else {
            return Ok(());
        };
        if header.mapping_id <= resume.mapping
            || !self.foreground()
            || !header
                .surfaces
                .iter()
                .any(|surface| surface.enabled && surface.foreground)
            || matches!(resume.intent, ResumeIntent::Focus(focus) if !focus.matches(header, &self.windows))
        {
            return Ok(());
        }
        let attachment = attachment.id;
        let reset = self.invalidate()?;
        match resume.intent {
            ResumeIntent::Viewer => self.input.queue_resume(reset, header, now),
            ResumeIntent::Focus(focus) => self.input.queue_focus_retry(reset, focus, header),
        }
        self.flush_keys(now)?;
        self.control(0, Command::RequestKeyframe { attachment }, now)?;
        self.log(
            json!({"event":"input_resume","attachment":attachment,"epoch":self.input.epoch(),"resume_after_mapping":resume.mapping,"presented_mapping":header.mapping_id}),
        );
        Ok(())
    }
    pub fn flush_keys(&mut self, now: Instant) -> Result<()> {
        if self.remote_allowed()
            && self.attachment.is_some()
            && !self.switching.busy()
            && let Some((ids, command)) = self.input.prepare()?
        {
            self.send_input(ids, command, now)?;
        }
        Ok(())
    }
    pub fn begin_click(
        &mut self,
        id: u64,
        header: &anyremote_session::media::VideoHeader,
        point: [i32; 2],
        button: anyremote_input::Button,
        now: Instant,
    ) -> Result<()> {
        self.require_remote()?;
        let attachment = self.attached()?;
        ensure!(
            header.attachment == attachment,
            "displayed mapping belongs to another attachment"
        );
        let target = crate::input_gate::hit_surface(point, header.size, &header.surfaces)
            .context("click has no captured native target")?;
        self.resume_after_cleanup = None;
        let (sequence, cancelled) =
            self.input
                .begin_click(header, target.window_id, button, now)?;
        for id in cancelled {
            self.error(
                id,
                "input_reset",
                "queued input invalidated by activation click",
            );
        }
        self.send_input(
            vec![id],
            InputCommand::BeginClick {
                sequence,
                epoch: self.input.epoch(),
                mapping_id: header.mapping_id,
                point,
                button: button.into(),
            },
            now,
        )?;
        self.control(0, Command::RequestKeyframe { attachment }, now)?;
        Ok(())
    }

    pub fn activate(&mut self, id: u64, mapping: u64, now: Instant) -> Result<()> {
        self.require_remote()?;
        let attachment = self.attached()?;
        self.invalidate()?;
        let wire = self.control(id, Command::Activate { attachment }, now)?;
        self.input.activate(wire, attachment, mapping, now);
        Ok(())
    }
    pub fn select(&mut self, id: u64, window: Option<u64>, now: Instant) -> Result<()> {
        ensure!(self.connected(), "not connected");
        if window.is_some() {
            self.require_remote()?;
        }
        ensure!(window != Some(0), "window id must be nonzero");
        let window = match window {
            Some(id) if self.windows.iter().any(|w| w.window_id == id) => Some(
                crate::window_catalog::root(&self.windows, id)
                    .context("popup has no confirmed independent owner")?,
            ),
            other => other,
        };
        if let Some(old) = self.switching.select(Selection { id, window }) {
            self.error(
                old.id,
                "superseded",
                "a newer window selection replaced this request",
            );
        }
        self.log(
            json!({"event":"selection","id":id,"window_id":window,"attachment":self.attachment}),
        );
        self.drive_switch(None, now)
    }
    fn cancel_selection(&mut self, code: &str, reason: &str) {
        if let Some(selection) = self.switching.cancel() {
            self.error(selection.id, code, reason);
        }
    }
    fn clear_attachment(&mut self, queue: bool) -> Result<()> {
        self.invalidate()?;
        self.attachment = None;
        self.observed_mapping = 0;
        self.effects.push(Effect::ClearVideo { queue });
        Ok(())
    }
    fn drive_switch(&mut self, completion: Option<&ServerEvent>, now: Instant) -> Result<()> {
        let current = self.attachment.as_ref().map(|a| (a.id, a.window_id));
        let Some(plan) = self.switching.plan(current) else {
            return Ok(());
        };
        match plan {
            Plan::Send(step) => {
                self.invalidate()?;
                self.remembered = None;
                self.effects.push(Effect::ClearVideo { queue: true });
                let command = match step {
                    Step::Detach(attachment) => Command::Detach { attachment },
                    Step::Attach(window_id) => Command::Attach { window_id },
                };
                let wire = self.control(0, command, now)?;
                self.switching.sent(wire, step);
            }
            Plan::Complete(selection) => {
                self.remembered = selection.window;
                if let Some(window) = selection.window {
                    self.effects.push(Effect::SelectWindow(window));
                }
                if selection.id != 0 {
                    // Local no-op is a local result, never a forged protocol reply with id=0.
                    let message = completion.map(|e|serde_json::to_value(e).expect("protocol serialization"))
                        .unwrap_or_else(|| json!({"Attached":{"attachment":self.attachment,
                            "window":self.windows.iter().find(|w|Some(w.window_id)==selection.window)}}));
                    self.log(json!({"event":"reply","id":selection.id,"wire_id":completion.and_then(ServerEvent::request_id),"message":message,"unchanged":completion.is_none()}));
                } else {
                    self.log(json!({"event":"selection_complete","id":selection.id,"window_id":selection.window,"attachment":self.attachment,"unchanged":completion.is_none()}));
                }
            }
        }
        Ok(())
    }
    pub fn connect(&mut self, id: u64) -> Result<()> {
        ensure!(
            self.connection == Connection::Disconnected,
            "disconnect before reconnect"
        );
        self.connection = Connection::Connecting;
        self.effects.push(Effect::Connect(id));
        Ok(())
    }
    pub fn disconnect(&mut self, id: u64) -> Result<()> {
        self.cancel_selection("disconnected", "window selection cancelled by disconnect");
        self.invalidate()?;
        self.authority.disconnected();
        self.connection = Connection::Disconnecting;
        self.effects.push(Effect::Disconnect(id));
        Ok(())
    }
    pub fn on_connected(&mut self) {
        if self.connection == Connection::Connecting {
            self.connection = Connection::Connected;
        }
    }
    pub fn on_disconnected(&mut self, reason: &str) -> Result<()> {
        self.connection = Connection::Disconnected;
        self.authority.disconnected();
        self.text_observation = None;
        self.lease = LeaseState::Available;
        if self.switching.busy() {
            self.remembered = None;
        }
        if let Some(selection) = self.switching.disconnected() {
            self.error(selection.id, "disconnected", reason);
        }
        let pending: Vec<_> = self.pending.drain().map(|(_, p)| p).collect();
        for pending in pending {
            for id in pending.ids {
                if id != 0 {
                    self.error(id, "disconnected", reason);
                }
            }
        }
        self.clear_attachment(true)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|p| p.started + Duration::from_secs(10))
            .chain(self.resume_after_cleanup.map(|resume| resume.deadline))
            .chain(self.switching.cleanup_deadline())
            .min()
    }
    pub fn timeout(&mut self, now: Instant) -> Result<()> {
        if self
            .switching
            .cleanup_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            let attachment = self
                .switching
                .cleanup_attachment()
                .expect("cleanup deadline");
            self.switching.fail_cleanup(attachment);
            self.cancel_selection(
                "cleanup_timeout",
                "text cleanup was not confirmed; select again only after recovery",
            );
        }
        if self
            .resume_after_cleanup
            .is_some_and(|resume| now >= resume.deadline)
        {
            if matches!(
                self.resume_after_cleanup.map(|r| r.intent),
                Some(ResumeIntent::Focus(_))
            ) {
                self.error(0, "focus_recovery_timeout", "focus reset recovery did not receive a fresh foreground mapping before its deadline");
            }
            self.resume_after_cleanup = None;
        }
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.error(
                0,
                "request_timeout",
                "server acknowledgment deadline exceeded; closing connection",
            );
            self.disconnect(0)?;
            let pending: Vec<_> = self.pending.drain().map(|(_, p)| p).collect();
            for pending in pending {
                for id in pending.ids {
                    if id != 0 {
                        self.error(
                            id,
                            "request_timeout",
                            "connection retired after missing acknowledgment",
                        );
                    }
                }
            }
        }
        Ok(())
    }
    fn update_window(&mut self, window: &WindowInfo) {
        if let Some(old) = self
            .windows
            .iter_mut()
            .find(|w| w.window_id == window.window_id)
        {
            *old = window.clone();
        } else {
            self.windows.push(window.clone());
        }
        self.effects.push(Effect::WindowsChanged);
    }
    fn update_app(&mut self, app: &AppInfo) -> Result<()> {
        if let Some(old) = self.apps.iter_mut().find(|old| old.app_id == app.app_id) {
            *old = app.clone();
        } else {
            ensure!(self.apps.len() < 64, "APP catalog exceeds limit");
            self.apps.push(app.clone());
        }
        Ok(())
    }

    fn observe_text(&mut self, attachment: u64, generation: u64, cleanup: Option<&CleanupResult>) {
        let relevant = self.attachment.as_ref().is_some_and(|a| a.id == attachment)
            || self.switching.cleanup_attachment() == Some(attachment);
        if !relevant
            || self
                .text_observation
                .as_ref()
                .is_some_and(|old| old.attachment == attachment && old.generation > generation)
        {
            return;
        }
        match &mut self.text_observation {
            Some(old) if old.attachment == attachment && old.generation == generation => {
                if let Some(cleanup) = cleanup {
                    old.cleanup = Some(cleanup.clone());
                }
            }
            slot => {
                *slot = Some(TextObservation {
                    attachment,
                    generation,
                    cleanup: cleanup.cloned(),
                })
            }
        }
    }

    fn resume_switch_after_text(&mut self, now: Instant) -> Result<()> {
        let Some(attachment) = self.switching.cleanup_attachment() else {
            return Ok(());
        };
        if let Some(text) = &self.text_observation
            && text.attachment == attachment
        {
            if matches!(&text.cleanup, Some(CleanupResult::Pending { error }) if error.code != anyremote_session::ErrorCode::TextCleanupInProgress)
            {
                self.switching.fail_cleanup(attachment);
                self.cancel_selection(
                    "cleanup_pending",
                    "native text cleanup failed; automatic window switch cancelled",
                );
                return Ok(());
            }
            self.switching.text_cleanup(
                attachment,
                text.generation,
                matches!(text.cleanup, Some(CleanupResult::Complete)),
            );
        }
        self.switching
            .lease_available(self.lease == LeaseState::Available);
        if self.switching.finish_cleanup() {
            self.drive_switch(None, now)?;
        }
        Ok(())
    }
    pub fn server(&mut self, event: ServerEvent, now: Instant) -> Result<()> {
        event.validate()?;
        if !self.connected() {
            return Ok(());
        }
        let wire = event.request_id().map(RequestId::get);
        let pending = wire.and_then(|id| self.pending.remove(&id));
        let current = |attachment| self.attachment.as_ref().is_some_and(|a| a.id == attachment);
        let relevant_input = match &event {
            ServerEvent::InputResult { attachment, .. }
            | ServerEvent::InputState { attachment, .. } => {
                current(*attachment) && !self.switching.busy() && self.remote_allowed()
            }
            _ => false,
        };
        match &event {
            ServerEvent::Welcome { session_id, .. } => {
                if self.session.is_some_and(|old| old != *session_id) {
                    self.remembered = None;
                    self.authority = authority::Authority::default();
                    self.apps.clear();
                    self.launchers.clear();
                    self.log(json!({"event":"session_changed","previous":self.session,"current":session_id,"reattach_required":true}));
                }
                self.session = Some(*session_id);
                self.control(0, Command::WindowsSessionStatus, now)?;
                self.control(0, Command::ListWindows, now)?;
                self.control(0, Command::ListApps, now)?;
                self.control(0, Command::ListLaunchers, now)?;
            }
            ServerEvent::WindowsSessionStatus { status, .. }
            | ServerEvent::LocalReturnRequested { status, .. }
            | ServerEvent::WindowsSessionChanged { status } => {
                if self.authority.observe(status)? {
                    self.revoke_intent()?;
                }
                if self.attachment.is_none()
                    && !self.switching.busy()
                    && self.remote_allowed()
                    && let Some(window) = self.remembered
                {
                    self.select(0, Some(window), now)?;
                }
            }
            ServerEvent::Launchers { launchers, .. } => self.launchers.clone_from(launchers),
            ServerEvent::Apps { apps, .. } => self.apps.clone_from(apps),
            ServerEvent::AppLaunched { app, .. }
            | ServerEvent::AppCloseRequested { app, .. }
            | ServerEvent::AppChanged { app } => self.update_app(app)?,
            ServerEvent::AppExited { app_id, .. } => self.apps.retain(|app| app.app_id != *app_id),
            ServerEvent::Attached {
                request_id,
                attachment,
                window,
            } => {
                if !self
                    .switching
                    .confirmed(request_id.get(), Step::Attach(attachment.window_id))
                {
                    self.error(
                        0,
                        "unexpected_attachment",
                        "unmatched attachment reply; closing connection",
                    );
                    self.disconnect(0)?;
                } else {
                    self.invalidate()?;
                    self.text_observation = None;
                    self.effects.push(Effect::ClearVideo { queue: false });
                    self.attachment = Some(attachment.clone());
                    self.observed_mapping = 0;
                    self.update_window(window);
                    self.effects
                        .push(Effect::SelectWindow(attachment.window_id));
                    self.drive_switch(Some(&event), now)?;
                    if !self.remote_allowed() {
                        self.effects.push(Effect::ClearVideo { queue: true });
                    }
                }
            }
            ServerEvent::Windows { windows, .. } => {
                self.windows.clone_from(windows);
                self.effects.push(Effect::WindowsChanged);
            }
            ServerEvent::Mapping {
                attachment,
                mapping_id,
                ..
            } if current(*attachment) => {
                self.observed_mapping = self.observed_mapping.max(*mapping_id);
            }
            ServerEvent::WindowOpened { window } | ServerEvent::WindowChanged { window } => {
                self.update_window(window)
            }
            ServerEvent::Detached {
                request_id,
                attachment,
                cleanup,
            } => {
                let confirmed = self
                    .switching
                    .confirmed(request_id.get(), Step::Detach(*attachment));
                let was_current = current(*attachment);
                if was_current {
                    self.clear_attachment(true)?;
                }
                if confirmed && matches!(cleanup, CleanupResult::Complete) {
                    self.drive_switch(Some(&event), now)?;
                } else if confirmed
                    && matches!(cleanup, CleanupResult::Pending { error } if error.code == anyremote_session::ErrorCode::TextCleanupInProgress)
                {
                    self.switching.wait_cleanup(*attachment, now);
                    if let Some(selection) = self.switching.complete_detach_intent() {
                        self.log(json!({"event":"reply","id":selection.id,"wire_id":wire,"message":event.diagnostic()}));
                    }
                    self.resume_switch_after_text(now)?;
                } else if confirmed || was_current {
                    self.remembered = None;
                    self.cancel_selection(
                        "cleanup_pending",
                        "retired attachment cleanup was not confirmed; select again to retry",
                    );
                }
            }
            ServerEvent::TextContext {
                attachment,
                generation,
                ..
            } => {
                self.observe_text(*attachment, *generation, None);
                self.resume_switch_after_text(now)?;
            }
            ServerEvent::TextResult {
                attachment,
                generation: Some(generation),
                cleanup,
                ..
            } => {
                self.observe_text(*attachment, *generation, cleanup.as_ref());
                self.resume_switch_after_text(now)?;
            }
            ServerEvent::TextState {
                attachment,
                generation,
                cleanup,
            } => {
                self.observe_text(*attachment, *generation, Some(cleanup));
                self.resume_switch_after_text(now)?;
            }
            ServerEvent::Lease { lease } => {
                self.lease = lease.clone();
                self.resume_switch_after_text(now)?;
            }
            ServerEvent::AttachmentRetired { attachment, .. } if current(*attachment) => {
                self.remembered = None;
                self.cancel_selection(
                    "attachment_retired",
                    "current attachment was retired by the host",
                );
                self.clear_attachment(true)?;
            }
            ServerEvent::Activation {
                request_id,
                attachment,
                outcome,
                window,
            } if current(*attachment) && !self.switching.busy() && self.remote_allowed() => {
                if self.input.activation(
                    request_id.get(),
                    *outcome,
                    window.window_id,
                    window.geometry.input_revision,
                )? {
                    self.update_window(window);
                    self.flush_keys(now)?;
                    self.control(
                        0,
                        Command::RequestKeyframe {
                            attachment: *attachment,
                        },
                        now,
                    )?;
                }
            }
            ServerEvent::InputResult {
                sequence,
                outcome,
                state,
                cleanup,
                ..
            } if relevant_input => {
                let is_current = pending
                    .as_ref()
                    .is_some_and(|p| p.epoch == Some(self.input.epoch()));
                if is_current {
                    let invalid = if let Some(state) = state {
                        self.input
                            .snapshot(*sequence, &state.keyboard.clone().into())?
                    } else {
                        false
                    };
                    if invalid || matches!(outcome, InputOutcome::Rejected { .. }) {
                        let recovery = if pending.as_ref().is_some_and(|p| p.reset)
                            && matches!(cleanup, Some(CleanupResult::Complete))
                            && state.as_ref().is_some_and(|s| !s.keyboard.synchronized)
                            && matches!(outcome, InputOutcome::Rejected { error }
                                if matches!(error.code, anyremote_session::ErrorCode::InputRejected | anyremote_session::ErrorCode::StaleGeometry))
                        {
                            self.input.focus_recovery(now)
                        } else {
                            None
                        };
                        let failed_retry = self.input.focus_retry();
                        self.invalidate()?;
                        if let Some(focus) = recovery {
                            self.resume_after_cleanup = Some(ResumeAfterCleanup {
                                epoch: state.as_ref().map_or(0, |s| s.keyboard.epoch),
                                mapping: self.observed_mapping,
                                deadline: focus.deadline(),
                                intent: ResumeIntent::Focus(focus),
                            });
                            let attachment = self.attached()?;
                            self.control(0, Command::RequestKeyframe { attachment }, now)?;
                            self.log(json!({"event":"focus_recovery","attachment":attachment,
                                "after_mapping":self.observed_mapping,"epoch":self.input.epoch()}));
                        } else if cleanup.is_none() && !pending.as_ref().is_some_and(|p| p.release)
                        {
                            self.send_input(vec![0], InputCommand::Release, now)?;
                        }
                        if failed_retry {
                            self.error(
                                0,
                                "focus_recovery_failed",
                                "focus reset retry rejected; explicit focus is required",
                            );
                        }
                    } else {
                        self.flush_keys(now)?;
                    }
                }
            }
            ServerEvent::InputState {
                state,
                cleanup,
                resume_after_mapping,
                ..
            } if relevant_input => {
                let repeated_cleanup = !state.keyboard.synchronized
                    && self
                        .resume_after_cleanup
                        .is_some_and(|resume| resume.epoch == state.keyboard.epoch);
                if repeated_cleanup {
                    if let Some(mapping) = resume_after_mapping {
                        let resume = self
                            .resume_after_cleanup
                            .as_mut()
                            .expect("pending cleanup checked");
                        resume.mapping = resume.mapping.max(*mapping);
                    } else if !matches!(cleanup, Some(CleanupResult::Complete))
                        || !self
                            .resume_after_cleanup
                            .is_some_and(|r| matches!(r.intent, ResumeIntent::Focus(_)))
                    {
                        self.resume_after_cleanup = None;
                    }
                } else if self.input.snapshot(None, &state.keyboard.clone().into())? {
                    self.invalidate()?;
                    if self.input.focused()
                        && let Some(mapping) = resume_after_mapping
                    {
                        self.resume_after_cleanup = Some(ResumeAfterCleanup {
                            epoch: state.keyboard.epoch,
                            mapping: *mapping,
                            deadline: now + Duration::from_secs(5),
                            intent: ResumeIntent::Viewer,
                        });
                    }
                    if cleanup.is_none() {
                        self.send_input(vec![0], InputCommand::Release, now)?;
                    }
                }
            }
            ServerEvent::WindowClosed { window_id } => {
                if self.remembered == Some(*window_id) {
                    self.remembered = None;
                }
                self.windows.retain(|w| w.window_id != *window_id);
                self.effects.push(Effect::WindowsChanged);
                if self
                    .switching
                    .desired()
                    .is_some_and(|s| s.window == Some(*window_id))
                {
                    self.cancel_selection(
                        "window_closed",
                        "selected window closed during transition",
                    );
                }
                if Some(*window_id) == self.attachment.as_ref().map(|a| a.window_id) {
                    self.remembered = None;
                    self.cancel_selection(
                        "window_closed",
                        "current source closed during transition",
                    );
                    self.clear_attachment(true)?;
                }
            }
            ServerEvent::AppClosed { app_id } => {
                let removed = |id| {
                    self.windows
                        .iter()
                        .any(|w| w.window_id == id && w.app_id == *app_id)
                };
                let remembered_closed = self.remembered.is_some_and(removed);
                let selection_closed = self
                    .switching
                    .desired()
                    .and_then(|s| s.window)
                    .is_some_and(removed);
                let attachment_closed = self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.app_id == *app_id);
                self.windows.retain(|w| w.app_id != *app_id);
                self.effects.push(Effect::WindowsChanged);
                if remembered_closed || attachment_closed {
                    self.remembered = None;
                }
                if selection_closed || attachment_closed {
                    self.cancel_selection(
                        "app_closed",
                        "selected APP has no remaining admitted windows",
                    );
                }
                if attachment_closed {
                    self.clear_attachment(true)?;
                }
            }
            ServerEvent::Error { request_id, .. } => {
                if self.switching.failed(request_id.get()) {
                    if let Some(selection) = self.switching.cancel() {
                        self.log(json!({"event":"reply","id":selection.id,"wire_id":wire,"message":event}));
                    }
                    if let Some(attachment) = &self.attachment {
                        self.effects
                            .push(Effect::SelectWindow(attachment.window_id));
                        self.control(
                            0,
                            Command::RequestKeyframe {
                                attachment: attachment.id,
                            },
                            now,
                        )?;
                    }
                }
                if self.input.activating(request_id.get()) {
                    self.release(now)?;
                }
            }
            _ => {}
        }
        self.authority.completed(wire);
        let diagnostic = event.diagnostic();
        if let Some(pending) = pending {
            for id in pending.ids {
                if id == 0 {
                    self.log(json!({"event":"server","message":diagnostic}));
                } else {
                    self.log(json!({"event":"reply","id":id,"wire_id":wire,"message":diagnostic}));
                }
            }
        } else {
            self.log(json!({"event":"server","message":diagnostic}));
        }
        Ok(())
    }
}

#[cfg(test)]
mod focus_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod text_tests;
