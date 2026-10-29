//! Sticky local authority over one Windows logon lifetime. Observations are
//! cached off the input actor; no network command can renew the local grant.
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    CleanupResult, WindowsSessionInfo, WindowsSessionReason as Reason, WindowsSessionState as State,
};
use anyremote_windows_session::{
    ConnectionState, LockState, Session, SessionIdentity, SessionObserver,
};
use sha2::{Digest, Sha256};
use std::path::Path;
use windows::{
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::*,
    },
    core::PCWSTR,
};

pub(crate) const LOCAL_GENERATION: u64 = 1;

#[path = "../../windows-session-host/src/control_model.rs"]
mod control_model;
use control_model::{AgentConfig, AgentSignal};

struct Handle(HANDLE);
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

/// Proves that a failed startup never admitted network-owned input. Once the
/// network service can receive requests, only the runtime may confirm cleanup.
/// The coordinator grants this proof to at most one host per run; a duplicate
/// startup must not report cleanup on behalf of an already active host.
pub(crate) struct StartupCleanup {
    cleaned: Option<Handle>,
}
impl StartupCleanup {
    pub fn new(config_path: Option<&Path>) -> Result<Self> {
        let Some(path) = config_path else {
            return Ok(Self { cleaned: None });
        };
        let session = Session::current().context("identify current Windows logon")?;
        let config = load_config(path, session.identity())?;
        // Complete all identity/control validation before consuming the one
        // startup claim. Authority must never consume or replenish this event.
        let control = Control::new(&config)?;
        let claim = open(&config, AgentSignal::StartupClaim, false)?;
        Self::claim(control.cleaned, &claim)
    }

    fn claim(cleaned: Handle, claim: &Handle) -> Result<Self> {
        // SAFETY: the caller retains the coordinator's auto-reset claim event;
        // a successful wait consumes its single grant without waiting or retry.
        match unsafe { WaitForSingleObject(claim.0, 0) } {
            WAIT_OBJECT_0 => Ok(Self {
                cleaned: Some(cleaned),
            }),
            WAIT_TIMEOUT => {
                anyhow::bail!("coordinator startup claim is unavailable or already consumed")
            }
            _ => Err(windows::core::Error::from_thread())
                .context("consume coordinator startup claim"),
        }
    }

    pub fn disarm(&mut self) {
        self.cleaned = None;
    }
}
impl Drop for StartupCleanup {
    fn drop(&mut self) {
        if let Some(cleaned) = &self.cleaned {
            // SAFETY: this retained event belongs to the validated coordinator
            // and exact logon lifetime. No network request was ever admitted.
            if let Err(error) = unsafe { SetEvent(cleaned.0) } {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "startup cleanup notification failed: {error}"
                );
            }
        }
    }
}

pub(crate) struct Authority {
    observer: Option<SessionObserver>,
    control: Option<Control>,
    status: WindowsSessionInfo,
    console: bool,
    cleaned: bool,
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
            observer: Some(observer),
            control: config.as_ref().map(Control::new).transpose()?,
            status,
            console: snapshot.is_console(),
            cleaned: false,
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
    fn revise(&mut self) -> Result<()> {
        self.status.revision = self
            .status
            .revision
            .checked_add(1)
            .context("session authority revision exhausted")?;
        Ok(())
    }
    pub fn revoke(&mut self, reason: Reason) -> Result<bool> {
        if !self.allowed() {
            // A fresh native observation may explain an earlier cache
            // invalidation. Refine its reason without renewing authority or
            // replacing an explicit return with our own console transition.
            if self.status.reason == Some(Reason::Unavailable) && reason != Reason::Unavailable {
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
                    self.console = change.snapshot.is_console();
                    if change.causes.local_takeover {
                        reason = Some(Reason::LocalTakeover);
                    } else if change.causes.logoff {
                        reason = Some(Reason::Logoff);
                    } else if change.causes.lock || change.snapshot.lock != LockState::Unlocked {
                        reason = Some(Reason::Locked);
                    } else if change.causes.remote_disconnect
                        || change.snapshot.state != ConnectionState::Active
                    {
                        reason = Some(Reason::Disconnected);
                    }
                }
                Ok(None) => {}
                Err(anyremote_windows_session::Error::StateChanged) => {
                    // The observer has received a transition but is still
                    // refreshing native facts. Revoke before another request;
                    // keep observing so console/cleanup completion is visible.
                    self.console = false;
                    reason = Some(Reason::Unavailable);
                }
                Err(error) => {
                    eprintln!("Windows session observation failed: {error}");
                    self.observer = None;
                    self.console = false;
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
mod tests;
