//! Local preparation and one-shot admission before the provider handoff.
use super::{Events, STARTUP, phase, record_failed_launch, save, signaled};
use crate::{
    control_model::{AgentSignal, InputPreparation},
    journal::{Journal, LaunchRecovery, Phase, require_startable},
    native,
    provider_model::Signal,
};
use anyhow::{Context, Result, ensure};
use anyremote_windows_session::{LaunchOptions, Process, Session, SessionObserver};
use std::time::{Duration, Instant};
use windows::Win32::{Foundation::HANDLE, System::SystemInformation::GetTickCount64};

pub(super) const INSTALLATION: Duration = Duration::from_secs(300);
pub(super) const INPUT_PREPARATION: Duration = Duration::from_secs(345);
const ACTIVATION_FROM_PREPARED: Duration = Duration::from_secs(130);

pub(super) fn absolute_deadline(deadline: Instant) -> u64 {
    native::now_100ns().saturating_add(
        deadline
            .saturating_duration_since(Instant::now())
            .as_nanos()
            .min(u64::MAX as u128) as u64
            / 100,
    )
}

pub(super) fn tick_ms() -> u64 {
    // SAFETY: shared monotonic uptime query takes no pointers.
    unsafe { GetTickCount64() }
}

pub(super) fn activation_cutoff(connect_ms: u64, prepared: Option<u64>) -> u64 {
    let handoff = connect_ms.saturating_add(STARTUP.as_millis() as u64);
    prepared.map_or(handoff, |cutoff| cutoff.min(handoff))
}

pub(super) fn prepared_cutoff(host_deadline_ms: u64, observed_ms: u64) -> Result<u64> {
    ensure!(
        host_deadline_ms > observed_ms.saturating_add(5_000),
        "input preparation deadline already elapsed"
    );
    Ok(host_deadline_ms
        .saturating_sub(5_000)
        .min(observed_ms.saturating_add(ACTIVATION_FROM_PREPARED.as_millis() as u64)))
}

pub(super) fn wait_installation(events: &Events, deadline: Instant) -> Result<()> {
    native::wait(
        &[
            events.a(AgentSignal::Revoke),
            events.a(AgentSignal::ReturnRequested),
            events.a(AgentSignal::Stop),
            events.p(Signal::Failed),
            events.p(Signal::Done),
            events.installation_ready.0,
        ],
        Some(deadline),
    )?;
    require_startup_authority(events, None)?;
    ensure!(
        Instant::now() < deadline && signaled(events.installation_ready.0)?,
        "installation confirmation expired"
    );
    Ok(())
}

pub(super) fn launch_agent(
    journal: &mut Journal,
    events: &Events,
    session: &Session,
    launch: &LaunchOptions,
    host: &mut Option<Process>,
) -> Result<()> {
    ensure!(
        !journal.agent_launch_requested && host.is_none(),
        "agent launch is single-use"
    );
    journal.agent_launch_requested = true;
    journal.launch_recovery = LaunchRecovery::Unknown;
    phase(journal, Phase::LaunchingAgent)?;
    native::signal(events.a(AgentSignal::StartupClaim))?;
    match session.launch(launch) {
        Ok(created) => *host = Some(created),
        Err(error) => {
            if let anyremote_windows_session::Error::LaunchCleanup { process, .. } = &error {
                record_failed_launch(journal, process).with_context(|| format!("{error}"))?;
            } else {
                journal.agent_launch_requested = false;
                journal.launch_recovery = LaunchRecovery::Clear;
                save(journal)?;
            }
            return Err(error.into());
        }
    }
    journal.host = Some(host.as_ref().unwrap().identity().clone());
    journal.launch_recovery = LaunchRecovery::Clear;
    save(journal)
}

pub(super) fn require_console_before_connect(
    journal: &Journal,
    events: &Events,
    host: &Process,
) -> Result<()> {
    require_startup_authority(events, Some(host))?;
    let fresh = Session::open_checked(&journal.session)?.read()?;
    require_startable(&fresh)?;
    ensure!(
        fresh.is_console(),
        "input preparation left the original console"
    );
    // WTS queries can block; a same-user preparation signal never bypasses H's lifetime.
    require_startup_authority(events, Some(host))?;
    Ok(())
}

pub(super) fn require_startup_authority(events: &Events, host: Option<&Process>) -> Result<()> {
    ensure!(
        !signaled(events.a(AgentSignal::Revoke))?
            && !signaled(events.a(AgentSignal::ReturnRequested))?
            && !signaled(events.a(AgentSignal::Stop))?,
        "startup canceled"
    );
    if let Some(host) = host {
        ensure!(!signaled(host.handle())?, "startup host exited");
    }
    ensure!(
        !signaled(events.p(Signal::Failed))?,
        "provider failed before admission"
    );
    ensure!(
        !signaled(events.p(Signal::Done))?,
        "provider closed before admission"
    );
    Ok(())
}

pub(super) fn request_provider_connect(
    journal: &mut Journal,
    events: &Events,
    host: Option<&Process>,
    cutoff: u64,
) -> Result<()> {
    // Reject an already-ended provider before recording an irreversible intent.
    require_startup_authority(events, host)?;
    ensure!(tick_ms() < cutoff, "Connect cutoff expired");
    journal.provider_requested = true;
    phase(journal, Phase::Connecting)?;
    // Persistence may take time. A later failure keeps the durable intent true;
    // neither a missed reply nor a pre-Connect log proves native Close.
    require_startup_authority(events, host)?;
    ensure!(tick_ms() < cutoff, "Connect cutoff expired");
    native::signal(events.p(Signal::Connect))
}

pub(super) fn wait_preparation_change(
    events: &Events,
    host: HANDLE,
    observer: HANDLE,
    include_prepared: bool,
    deadline: Instant,
) -> Result<()> {
    let mut wait = vec![
        host,
        events.a(AgentSignal::Revoke),
        events.a(AgentSignal::ReturnRequested),
        events.a(AgentSignal::Stop),
        events.p(Signal::Failed),
        events.p(Signal::Done),
        observer,
    ];
    if include_prepared {
        wait.push(events.a(AgentSignal::InputPrepared));
    }
    native::wait(&wait, Some(deadline))?;
    Ok(())
}

pub(super) fn wait_input_prepared(
    journal: &Journal,
    events: &Events,
    observer: &SessionObserver,
    host: &Process,
    deadline: Instant,
    preparation: &mut native::PreparationReceipt,
) -> Result<InputPreparation> {
    loop {
        ensure!(
            Instant::now() < deadline,
            "local input preparation deadline expired"
        );
        require_console_before_connect(journal, events, host)?;
        let mut refreshed = false;
        for _ in 0..256 {
            match observer.try_recv() {
                Ok(Some(change)) => ensure!(
                    !change.causes.logoff
                        && !change.causes.lock
                        && !change.causes.remote_disconnect
                        && !change.causes.remote_connect,
                    "session changed during local consent"
                ),
                Ok(None) => {
                    refreshed = true;
                    break;
                }
                Err(anyremote_windows_session::Error::StateChanged) => break,
                Err(error) => return Err(error.into()),
            }
        }
        if refreshed && signaled(events.a(AgentSignal::InputPrepared))? {
            let receipt = preparation.read()?;
            ensure!(
                receipt.run_id == journal.run_id
                    && receipt.generation == journal.generation
                    && receipt.host == *host.identity(),
                "input preparation receipt belongs to another host/run"
            );
            prepared_cutoff(receipt.activate_by_tick_ms, tick_ms())?;
            return Ok(receipt);
        }
        wait_preparation_change(events, host.handle(), observer.event(), refreshed, deadline)?;
    }
}
