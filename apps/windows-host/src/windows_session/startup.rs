//! Preparation owns control handles until successful runtime handoff or Stop.
use super::*;
use crate::{broker_bootstrap, broker_launch::Supervision, broker_peer};
use control_model::{
    ACTIVATION_FILE, Activation, INPUT_PREPARATION_FILE, InputBackend, InputPreparation,
};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    sync::Arc,
};
use windows::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle},
    Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
};

pub(crate) struct StartupControl {
    path: PathBuf,
    config: AgentConfig,
    control: Arc<Control>,
}

pub(crate) struct Watch {
    stop: Arc<Handle>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: This private event wakes the wait before its retained handles close.
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl StartupControl {
    pub fn new(path: Option<&Path>) -> Result<Option<Self>> {
        let Some(path) = path else {
            return Ok(None);
        };
        let session = Session::current()?;
        let config = load_config(path, session.identity())?;
        let control = Arc::new(Control::new(&config)?);
        let claim = open(&config, AgentSignal::StartupClaim, false)?;
        consume_claim(&claim)?;
        Ok(Some(Self {
            path: path.to_owned(),
            config,
            control,
        }))
    }

    pub fn generation(&self) -> u64 {
        self.config.generation
    }

    pub fn broker_path(&self) -> Option<&Path> {
        match &self.config.input_backend {
            InputBackend::MediumOnly => None,
            InputBackend::DesktopHigh { installed_broker } => Some(installed_broker),
        }
    }

    pub fn watch(&self, supervision: Supervision) -> Result<Watch> {
        // SAFETY: Private, unnamed manual-reset event for joining this watcher.
        let stop = Arc::new(Handle(unsafe { CreateEventW(None, true, false, None)? }));
        let finished = stop.clone();
        let control = self.control.clone();
        let thread = std::thread::Builder::new()
            .name("anyremote-startup-authority".into())
            .spawn(move || {
                // SAFETY: Both Arcs retain every borrowed process/event handle.
                let result = unsafe {
                    WaitForMultipleObjects(
                        &[
                            control.owner.0,
                            control.revoke.0,
                            control.stop.0,
                            finished.0,
                        ],
                        false,
                        INFINITE,
                    )
                };
                if result.0 != WAIT_OBJECT_0.0 + 3 {
                    supervision.cancel();
                }
            })?;
        Ok(Watch {
            stop,
            thread: Some(thread),
        })
    }

    pub fn require_console(&self) -> Result<()> {
        let session = Session::current()?;
        ensure!(
            session.identity() == &self.config.session,
            "original startup login changed"
        );
        let snapshot = session.read()?;
        ensure!(
            snapshot.state == ConnectionState::Active
                && snapshot.lock == LockState::Unlocked
                && snapshot.is_console(),
            "local High consent requires the original unlocked console"
        );
        self.require_live()
    }

    fn require_live(&self) -> Result<()> {
        // SAFETY: Control retains the exact coordinator and run events.
        unsafe {
            ensure!(
                WaitForSingleObject(self.control.owner.0, 0) == WAIT_TIMEOUT
                    && WaitForSingleObject(self.control.revoke.0, 0) == WAIT_TIMEOUT
                    && WaitForSingleObject(self.control.stop.0, 0) == WAIT_TIMEOUT,
                "coordinator startup authority ended"
            );
        }
        Ok(())
    }

    pub async fn activate(&self, activate_by_tick_ms: u64) -> Result<Activation> {
        self.require_live()?;
        let now = broker_bootstrap::tick_ms();
        ensure!(
            activate_by_tick_ms > now
                && activate_by_tick_ms - now <= broker_bootstrap::HOST_ACTIVATION_MS,
            "invalid input preparation cutoff"
        );
        let preparation = InputPreparation {
            run_id: self.config.run_id.clone(),
            generation: self.config.generation,
            host: current_identity(&self.config)?,
            activate_by_tick_ms,
        };
        let directory = self
            .path
            .parent()
            .context("agent configuration needs a directory")?;
        let path = directory.join(INPUT_PREPARATION_FILE);
        let mut receipt = OpenOptions::new()
            .write(true)
            .truncate(true)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        receipt.write_all(&serde_json::to_vec(&preparation)?)?;
        receipt.flush()?;
        receipt.sync_all()?;
        let name = self.config.event_name(AgentSignal::InputPrepared);
        let wide: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: Preparation is a signal-only event; H cannot consume a waiter.
        let prepared =
            Handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr()))? });
        // SAFETY: The retained event was opened with signal-only access.
        unsafe {
            SetEvent(prepared.0)?;
        }
        let activate = open(&self.config, AgentSignal::Activate, false)?;
        let handle = duplicate(&activate)?;
        let ready = broker_peer::wait_handle(
            handle,
            Some(broker_bootstrap::remaining_ticks(activate_by_tick_ms)?),
        )
        .await?;
        ensure!(ready, "coordinated input activation timed out");
        self.require_live()?;
        let activation = read_activation(&self.path, &self.config)?;
        ensure!(
            activation.activate_by_tick_ms <= activate_by_tick_ms,
            "coordinator extended input preparation deadline"
        );
        self.validate_activation(&activation)?;
        drop(receipt);
        Ok(activation)
    }

    pub fn validate_activation(&self, activation: &Activation) -> Result<()> {
        self.require_live()?;
        broker_bootstrap::remaining_ticks(activation.activate_by_tick_ms)?;
        let session = Session::current()?;
        ensure!(
            session.identity() == &self.config.session,
            "activation belongs to another login"
        );
        let snapshot = session.read()?;
        ensure!(
            snapshot.state == ConnectionState::Active
                && snapshot.lock == LockState::Unlocked
                && snapshot
                    .console_session_id
                    .is_some_and(|id| id != snapshot.session_id)
                && snapshot.connect_time_100ns == activation.admitted_connect_time_100ns,
            "remote activation facts changed before input admission"
        );
        self.require_live()?;
        broker_bootstrap::remaining_ticks(activation.activate_by_tick_ms)?;
        Ok(())
    }

    pub fn request_return(&self) -> Result<()> {
        // SAFETY: Only this validated run's retained request event is signaled.
        unsafe {
            SetEvent(self.control.requested.0)?;
        }
        Ok(())
    }

    pub fn confirm_cleanup(&self) -> Result<()> {
        // SAFETY: The caller supplies the aggregate terminal proof before this call.
        unsafe {
            SetEvent(self.control.cleaned.0)?;
        }
        Ok(())
    }

    pub fn cleaned(&self) -> bool {
        // SAFETY: This manual-reset event remains retained by Control.
        unsafe { WaitForSingleObject(self.control.cleaned.0, 0) == WAIT_OBJECT_0 }
    }

    pub async fn stopped(&self) -> Result<()> {
        ensure!(
            broker_peer::wait_handle(duplicate(&self.control.stop)?, None).await?,
            "Stop wait ended unexpectedly"
        );
        Ok(())
    }
}

pub(super) fn consume_claim(claim: &Handle) -> Result<()> {
    // SAFETY: Consume exactly one coordinator-created auto-reset grant.
    match unsafe { WaitForSingleObject(claim.0, 0) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => anyhow::bail!("coordinator startup claim unavailable or already consumed"),
        _ => Err(windows::core::Error::from_thread()).context("consume coordinator startup claim"),
    }
}

fn duplicate(handle: &Handle) -> Result<Arc<OwnedHandle>> {
    let mut duplicated = HANDLE::default();
    // SAFETY: Source remains retained; duplicate is non-inheritable with the same rights.
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle.0,
            GetCurrentProcess(),
            &mut duplicated,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )?;
        Ok(Arc::new(OwnedHandle::from_raw_handle(duplicated.0)))
    }
}

fn current_identity(config: &AgentConfig) -> Result<anyremote_windows_session::ProcessIdentity> {
    let mut created = FILETIME::default();
    let (mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: Borrow the current pseudo handle and separate output storage.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )?;
    }
    Ok(anyremote_windows_session::ProcessIdentity {
        pid: std::process::id(),
        creation_time_100ns: u64::from(created.dwHighDateTime) << 32
            | u64::from(created.dwLowDateTime),
        session: config.session.clone(),
    })
}

pub(super) fn read_activation(path: &Path, config: &AgentConfig) -> Result<Activation> {
    let path = path
        .parent()
        .context("agent configuration needs a directory")?
        .join(ACTIVATION_FILE);
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    (&mut file).take(16 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16 * 1024, "activation record exceeds limit");
    let activation: Activation = serde_json::from_slice(&bytes)?;
    ensure!(
        activation.run_id == config.run_id
            && activation.generation == config.generation
            && activation.host == current_identity(config)?
            && activation.admitted_connect_time_100ns > 0
            && activation.activate_by_tick_ms != 0,
        "activation record does not match this retained host/run"
    );
    Ok(activation)
}
