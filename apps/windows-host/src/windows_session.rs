//! Sticky local authority over one Windows logon lifetime. Observations are
//! cached off the input actor; no network command can renew the local grant.
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    CleanupResult, WindowsSessionInfo, WindowsSessionReason as Reason, WindowsSessionState as State,
};
use anyremote_windows_session::{
    ConnectionState, LockState, Session, SessionChange, SessionIdentity, SessionObserver,
};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};
use windows::{
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::*,
    },
    core::PCWSTR,
};

pub(crate) const LOCAL_GENERATION: u64 = 1;

#[path = "../../windows-session-host/src/control_model.rs"]
// The same private model also contains coordinator-only installation helpers.
#[allow(dead_code)]
pub(crate) mod control_model;
use control_model::{AgentConfig, AgentSignal};
mod startup;
pub(crate) use startup::StartupControl;
mod display;
mod mode;
use display::PlacementGrant;
pub(crate) use display::{DisplayEpochEnded, DisplayGrant, RemoteDisplayBackend};
pub(crate) use mode::ModePermit;

struct Handle(HANDLE);
// SAFETY: Only process/event handles are wrapped here. Windows synchronizes
// their waits/signals; Arc ownership keeps each handle live through its users.
unsafe impl Send for Handle {}
// SAFETY: No thread-affine native object is stored in this wrapper.
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: owned native handle, closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
struct Control {
    owner: Handle,
    revoke: Handle,
    stop: Handle,
    requested: Handle,
    ready: Handle,
    cleaned: Handle,
    input_activity: Handle,
}
fn open(config: &AgentConfig, signal: AgentSignal, modify: bool) -> Result<Handle> {
    let name = config.event_name(signal);
    let wide: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let access = if modify {
        SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE
    } else {
        SYNCHRONIZATION_SYNCHRONIZE
    };
    // SAFETY: the coordinator created this exact protected event; opening never
    // creates objects or grants rights that are absent from its ACL.
    let handle = unsafe { OpenEventW(access, false, PCWSTR(wide.as_ptr())) }
        .with_context(|| format!("open coordinator agent event {name}"))?;
    Ok(Handle(handle))
}
impl Control {
    fn new(config: &AgentConfig) -> Result<Self> {
        // SAFETY: read/wait access to the explicitly named coordinator lifetime.
        let owner = Handle(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                config.controller_pid,
            )
            .with_context(|| format!("open coordinator process {}", config.controller_pid))?
        });
        let mut created = FILETIME::default();
        let (mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: retained process and independent writable output storage.
        unsafe {
            GetProcessTimes(owner.0, &mut created, &mut exited, &mut kernel, &mut user)
                .context("read coordinator process creation time")?;
        }
        ensure!(
            (u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
                == config.controller_created_100ns,
            "coordinator PID was reused"
        );
        let activity_name = config.input_activity_event_name();
        let activity_wide: Vec<_> = activity_name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: the host only signals this protected auto-reset event. It
        // must never consume the provider's activity notification by waiting.
        let input_activity = Handle(unsafe {
            OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(activity_wide.as_ptr()))
                .with_context(|| format!("open coordinator input activity event {activity_name}"))?
        });
        Ok(Self {
            owner,
            revoke: open(config, AgentSignal::Revoke, false)?,
            stop: open(config, AgentSignal::Stop, false)?,
            requested: open(config, AgentSignal::ReturnRequested, true)?,
            ready: open(config, AgentSignal::Ready, true)?,
            cleaned: open(config, AgentSignal::Cleaned, true)?,
            input_activity,
        })
    }
}

fn load_config(path: &Path, identity: &SessionIdentity) -> Result<AgentConfig> {
    ensure!(
        std::fs::metadata(path)
            .with_context(|| format!("read agent configuration metadata {}", path.display()))?
            .len()
            <= 16 * 1024,
        "agent configuration exceeds limit"
    );
    let bytes = std::fs::read(path)
        .with_context(|| format!("read agent configuration {}", path.display()))?;
    let config: AgentConfig = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse agent configuration {}", path.display()))?;
    config
        .validate()
        .map_err(anyhow::Error::msg)
        .context("validate agent configuration")?;
    ensure!(
        &config.session == identity,
        "agent belongs to another Windows logon lifetime"
    );
    Ok(config)
}

pub(crate) struct Authority {
    observer: Option<SessionObserver>,
    control: Option<Arc<Control>>,
    mode_epoch: Arc<()>,
    status: WindowsSessionInfo,
    console: bool,
    cleaned: bool,
    session_active_unlocked: bool,
    observer_failed: bool,
    admitted_connect_time_100ns: Option<i64>,
    display_grant: Option<DisplayGrant>,
    placement_grant: Option<PlacementGrant>,
    webauthn_pipe: Option<crate::passkey_bridge::PipeEndpoint>,
}
impl Authority {
    pub fn new(config_path: Option<&Path>) -> Result<Self> {
        let session = Session::current()?;
        let config = config_path
            .map(|path| load_config(path, session.identity()))
            .transpose()?;
        let observer = session.observe()?;
        let snapshot = observer.current()?;
        let allowed =
            snapshot.state == ConnectionState::Active && snapshot.lock == LockState::Unlocked;
        if config.is_some() {
            ensure!(
                allowed
                    && snapshot
                        .console_session_id
                        .is_some_and(|console| console != snapshot.session_id),
                "coordinated agent requires the confirmed remote session"
            );
        }
        let admitted_connect_time_100ns = if let (Some(path), Some(config)) = (config_path, &config)
            && matches!(
                config.input_backend,
                control_model::InputBackend::DesktopHigh { .. }
            ) {
            let activation = startup::read_activation(path, config)?;
            ensure!(
                snapshot.connect_time_100ns == activation.admitted_connect_time_100ns,
                "remote connection changed after coordinated activation"
            );
            Some(activation.admitted_connect_time_100ns)
        } else {
            None
        };
        let digest = Sha256::digest(serde_json::to_vec(session.identity())?);
        let status = WindowsSessionInfo {
            windows_session_id: session.identity().session_id,
            session_identity: format!("{digest:x}"),
            generation: config.as_ref().map_or(LOCAL_GENERATION, |c| c.generation),
            revision: 1,
            state: if allowed {
                State::RemoteAllowed
            } else {
                State::Unavailable
            },
            reason: if allowed {
                None
            } else {
                Some(Reason::Unavailable)
            },
            cleanup: CleanupResult::Complete,
        };
        Ok(Self {
            placement_grant: (allowed && snapshot.console_session_id.is_some()).then(|| {
                PlacementGrant {
                    session: session.identity().clone(),
                    connect_time_100ns: snapshot.connect_time_100ns,
                    console: snapshot.is_console(),
                    retired: false,
                }
            }),
            display_grant: config.as_ref().and_then(|config| {
                config.remote_display.as_ref().map(|assignment| {
                    let backend = match assignment {
                        control_model::RemoteDisplayAssignment::SingleMonitor => {
                            RemoteDisplayBackend::Idd
                        }
                        control_model::RemoteDisplayAssignment::LoopbackRdp { display_pipe } => {
                            RemoteDisplayBackend::LoopbackRdp {
                                display_pipe: display_pipe.clone(),
                            }
                        }
                    };
                    DisplayGrant {
                        run_id: config.run_id.clone(),
                        generation: config.generation,
                        session: config.session.clone(),
                        connect_time_100ns: snapshot.connect_time_100ns,
                        backend,
                    }
                })
            }),
            webauthn_pipe: config
                .as_ref()
                .map(|config| crate::passkey_bridge::PipeEndpoint {
                    session_id: config.session.session_id,
                    user_sid: config.session.user_sid.clone(),
                    pipe_path: config.webauthn_pipe_name(),
                }),
            observer: Some(observer),
            control: config.as_ref().map(Control::new).transpose()?.map(Arc::new),
            mode_epoch: Arc::new(()),
            status,
            console: snapshot.is_console(),
            cleaned: false,
            session_active_unlocked: allowed,
            observer_failed: false,
            admitted_connect_time_100ns,
        })
    }
    pub fn mark_ready(&self) -> Result<()> {
        ensure!(
            self.allowed(),
            "Windows authority was revoked before network startup"
        );
        if let Some(control) = &self.control {
            // SAFETY: initialization and the listening socket have completed.
            unsafe {
                SetEvent(control.ready.0)?;
            }
        }
        Ok(())
    }
    pub fn info(&self) -> WindowsSessionInfo {
        self.status.clone()
    }
    pub fn allowed(&self) -> bool {
        self.status.state == State::RemoteAllowed
    }
    pub(crate) fn webauthn_pipe(&self) -> Option<crate::passkey_bridge::PipeEndpoint> {
        self.webauthn_pipe.clone()
    }
    /// Record admitted user input; cleanup after revocation is not activity.
    pub fn record_user_activity(&self) -> Result<()> {
        if self.allowed()
            && let Some(control) = &self.control
        {
            // SAFETY: retained modify-only handle for this run's notification.
            unsafe { SetEvent(control.input_activity.0)? };
        }
        Ok(())
    }
    pub fn handles(&self) -> Vec<HANDLE> {
        let mut handles = Vec::new();
        if let Some(observer) = &self.observer {
            handles.push(observer.event());
        }
        if let Some(control) = &self.control {
            if self.allowed() {
                handles.extend([control.owner.0, control.revoke.0]);
            }
            handles.push(control.stop.0);
        }
        handles
    }
    pub fn stopping(&self) -> bool {
        // SAFETY: nonblocking query of retained coordinator-owned events.
        self.control
            .as_ref()
            .is_some_and(|c| unsafe { WaitForSingleObject(c.stop.0, 0) == WAIT_OBJECT_0 })
    }
    /// Returns true when an unmanaged `DirectDesktop` host has retired and
    /// completed terminal cleanup after a transient session transition (such as
    /// RDP connect/disconnect, console switch, or lock/unlock) and WTS now
    /// confirms the logon session is active and unlocked again.
    ///
    /// Exiting cleanly lets the supervising desktop app or Windows service
    /// launch a fresh host process with a new authority, display/capture epoch,
    /// and placement grant without ever renewing a revoked `Authority` in place.
    pub fn should_restart_direct_session(&self) -> bool {
        self.control.is_none()
            && !self.allowed()
            && self.cleaned
            && !self.observer_failed
            && self.session_active_unlocked
            && !matches!(
                self.status.reason,
                Some(Reason::ExplicitReturn | Reason::Logoff)
            )
    }
    /// Retained coordinator acknowledgement, without the already-revoked handles.
    pub fn stop_handle(&self) -> Option<HANDLE> {
        self.control.as_ref().map(|control| control.stop.0)
    }
    /// The observer's coalesced change event only, for cleanup after input
    /// authority has retired. Poll authority before rechecking display cleanup.
    pub(crate) fn observation_event(&self) -> Option<HANDLE> {
        self.observer.as_ref().map(SessionObserver::event)
    }
    fn revise(&mut self) -> Result<()> {
        self.invalidate_mode_permits();
        self.status.revision = self
            .status
            .revision
            .checked_add(1)
            .context("session authority revision exhausted")?;
        Ok(())
    }
    pub fn revoke(&mut self, reason: Reason) -> Result<bool> {
        if !self.allowed() {
            // A fresh native observation or coordinator revoke may explain an
            // earlier cache invalidation or transient remote disconnect during
            // physical local takeover. Refine its reason without renewing
            // authority or replacing an explicit return with a console edge.
            let refine_unavailable =
                self.status.reason == Some(Reason::Unavailable) && reason != Reason::Unavailable;
            let refine_coordinated_disconnect = self.control.is_some()
                && self.status.reason == Some(Reason::Disconnected)
                && matches!(reason, Reason::LocalTakeover | Reason::ExplicitReturn);
            if refine_unavailable || refine_coordinated_disconnect {
                self.status.reason = Some(reason);
                self.revise()?;
            }
            return Ok(false);
        }
        self.status.state = State::Returning;
        self.status.reason = Some(reason);
        self.status.cleanup = CleanupResult::Pending {
            error: anyremote_session::Failure {
                code: anyremote_session::ErrorCode::CleanupPending,
                message: "native input and text retirement is being confirmed".into(),
            },
        };
        self.revise()?;
        if let Some(control) = &self.control {
            // SAFETY: asks the owning coordinator to retire this run only.
            unsafe {
                SetEvent(control.requested.0)?;
            }
        }
        Ok(true)
    }
    fn apply_observation(&mut self, change: &SessionChange) -> Option<Reason> {
        let mut epoch_changed = false;
        if let Some(grant) = &mut self.placement_grant
            && (change.causes.local_takeover
                || change.causes.logoff
                || change.causes.lock
                || change.causes.remote_disconnect
                || change.causes.console_disconnect
                || change.causes.remote_connect
                || display::same_placement_epoch(grant, &change.snapshot).is_ok_and(|same| !same))
        {
            grant.retired = true;
            self.mode_epoch = Arc::new(());
            epoch_changed = true;
        }
        self.console = change.snapshot.is_console();
        self.session_active_unlocked = change.snapshot.state == ConnectionState::Active
            && change.snapshot.lock == LockState::Unlocked;
        if change.causes.local_takeover {
            // In coordinated exclusive sessions, physical console attachment
            // means a local user reclaimed the machine. In shared DirectDesktop
            // mode, moving between RDP and the physical console is a session
            // transport transition rather than an exclusive local takeover.
            Some(if self.control.is_some() {
                Reason::LocalTakeover
            } else {
                Reason::Disconnected
            })
        } else if change.causes.logoff {
            Some(Reason::Logoff)
        } else if change.causes.lock || change.snapshot.lock != LockState::Unlocked {
            Some(Reason::Locked)
        } else if change.causes.remote_disconnect
            || change.causes.console_disconnect
            || change.causes.remote_connect
            || epoch_changed
            || change.snapshot.state != ConnectionState::Active
            || self
                .admitted_connect_time_100ns
                .is_some_and(|epoch| epoch != change.snapshot.connect_time_100ns)
        {
            Some(Reason::Disconnected)
        } else {
            None
        }
    }
    /// Returns true only when this call revoked an existing local grant.
    pub fn poll(&mut self) -> Result<bool> {
        let mut reason = None;
        if let Some(control) = &self.control {
            // SAFETY: zero-time waits query the retained owner/event lifetimes.
            unsafe {
                if WaitForSingleObject(control.owner.0, 0) == WAIT_OBJECT_0 {
                    reason = Some(Reason::Unavailable);
                } else if WaitForSingleObject(control.revoke.0, 0) == WAIT_OBJECT_0 {
                    reason = Some(Reason::ExplicitReturn);
                }
            }
        }
        if let Some(observer) = &mut self.observer {
            match observer.try_recv() {
                Ok(Some(change)) => {
                    if let Some(observed_reason) = self.apply_observation(&change)
                        && (reason != Some(Reason::ExplicitReturn)
                            || observed_reason == Reason::LocalTakeover)
                    {
                        reason = Some(observed_reason);
                    }
                }
                Ok(None) => {}
                Err(anyremote_windows_session::Error::StateChanged) => {
                    // The observer has received a transition but is still
                    // refreshing native facts. Revoke before another request;
                    // keep observing so console/cleanup completion is visible.
                    self.console = false;
                    self.session_active_unlocked = false;
                    reason = Some(Reason::Unavailable);
                }
                Err(error) => {
                    crate::diagnostic!("Windows session observation failed: {error}");
                    self.observer = None;
                    self.console = false;
                    self.session_active_unlocked = false;
                    self.observer_failed = true;
                    reason = Some(Reason::Unavailable);
                }
            }
        }
        match reason {
            Some(reason) => self.revoke(reason),
            None => Ok(false),
        }
    }
    pub fn cleanup(&mut self, cleanup: CleanupResult) -> Result<bool> {
        if self.allowed() {
            return Ok(false);
        }
        let complete = matches!(cleanup, CleanupResult::Complete);
        let state = if complete && self.console {
            State::LocalOnly
        } else if self.observer.is_none() {
            State::Unavailable
        } else {
            State::Returning
        };
        let changed = self.status.cleanup != cleanup || self.status.state != state;
        if changed {
            self.status.cleanup = cleanup;
            self.status.state = state;
            self.revise()?;
        }
        if complete && !self.cleaned {
            if let Some(control) = &self.control {
                // SAFETY: keys and native text have independently confirmed release.
                unsafe {
                    SetEvent(control.cleaned.0)?;
                }
            }
            self.cleaned = true;
        }
        Ok(changed)
    }
}

#[cfg(test)]
pub(crate) mod tests;
