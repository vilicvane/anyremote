//! One owner of startup cleanup, from local setup through native handoff.
use crate::{
    broker_launch::{self, Supervision},
    input_broker::{BrokerSlot, InputBroker},
    network, runtime,
    windows_session::{self, StartupControl},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{CleanupResult, Identity, Server};
use std::{net::SocketAddr, path::PathBuf, time::Duration};

pub(crate) fn run(
    settings: runtime::Settings,
    identity: Option<PathBuf>,
    explicit_broker: Option<PathBuf>,
    listen: SocketAddr,
) -> Result<()> {
    let tokio = tokio::runtime::Runtime::new()?;
    let control = StartupControl::new(settings.session_control.as_deref())
        .context("claim coordinated startup authority")?;
    let supervision = Supervision::default();
    let slot = settings.input_broker.clone();
    let mut watch = None;
    let result = tokio.block_on(async {
        if let Some(control) = &control {
            watch = Some(control.watch(supervision.clone())?);
        }
        let broker = match &control {
            Some(control) => {
                ensure!(
                    explicit_broker.is_none(),
                    "coordinated input backend comes only from protected session configuration"
                );
                control.broker_path().map(PathBuf::from)
            }
            None => explicit_broker,
        };
        ensure!(
            broker.is_none() || settings.desktop,
            "High input requires explicit desktop authorization"
        );
        ensure!(
            settings.windows.len() + settings.app_windows.len() <= 64,
            "at most 64 explicitly authorized windows are supported"
        );
        let identity = Identity::load(&identity.context("--identity server.json is required")?)?;
        // Binding reserves the address, but no accept/serve task exists yet.
        // Port conflicts therefore fail before runas or any native input owner.
        let server = Server::bind(listen, &identity)?;
        if let Some(path) = broker {
            if let Some(control) = &control {
                control.require_console()?;
            }
            let prepared = cancel_on_authority(
                &supervision,
                broker_launch::prepare(path, control.is_some(), supervision.clone()),
            )
            .await?;
            let activation = if let Some(control) = &control {
                Some(
                    cancel_on_authority(
                        &supervision,
                        prepared
                            .wait_for_activation(control.activate(prepared.activate_by_tick_ms)),
                    )
                    .await?,
                )
            } else {
                None
            };
            let connected = cancel_on_authority(
                &supervision,
                prepared.activate(|| {
                    if let (Some(control), Some(activation)) = (&control, &activation) {
                        control.validate_activation(activation)?;
                    }
                    Ok(())
                }),
            )
            .await?;
            let generation = control.as_ref().map_or(
                windows_session::LOCAL_GENERATION,
                StartupControl::generation,
            );
            cancel_on_authority(
                &supervision,
                InputBroker::start_into(connected, generation, &slot),
            )
            .await?;
        }
        ensure!(
            !supervision.is_cancelled(),
            "session authority ended before native initialization"
        );
        let (ready, response) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("anyremote-windows".into())
            .spawn(move || runtime::run(settings, ready))?;
        let bridge = match response.recv() {
            Ok(Ok(bridge)) => bridge,
            Ok(Err(error)) => return Err(crate::join_failed_startup(thread, Some(error))),
            Err(_) => return Err(crate::join_failed_startup(thread, None)),
        };
        let served = network::serve(server, bridge.clone()).await;
        let _ = bridge.send(runtime::Message::Stop).await;
        let cleanup = thread
            .join()
            .map_err(|_| anyhow::anyhow!("Windows host thread panicked"))
            .and_then(|result| result);
        crate::complete_runtime(served, cleanup)
    });
    // The watcher, exact Shell/owner lifetimes and Control outlive both failed
    // initialization and terminal runtime teardown. Dropping a future is never
    // accepted as proof that Shell or the helper has ended.
    supervision.cancel();
    let settled = tokio.block_on(settle(control.as_ref(), &slot, &supervision));
    drop(watch);
    crate::complete_runtime(result, settled)
}

async fn cancel_on_authority<T>(
    supervision: &Supervision,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = supervision.cancelled() => anyhow::bail!("coordinator revoked input startup"),
        result = future => result,
    }
}

fn startup_cleaned(slot: &BrokerSlot, supervision: &Supervision) -> bool {
    if slot.transferred() {
        return false;
    }
    let terminal = matches!(slot.cleanup(), Some(CleanupResult::Complete));
    terminal || supervision.prehello_settled()
}

async fn settle(
    control: Option<&StartupControl>,
    slot: &BrokerSlot,
    supervision: &Supervision,
) -> Result<()> {
    if let Some(control) = control {
        control.request_return()?;
        loop {
            if !control.cleaned() && startup_cleaned(slot, supervision) {
                control.confirm_cleanup()?;
            }
            // Keep these manual events alive until S has persisted Cleaned and
            // explicitly acknowledged it with Stop. Coordinator death does not
            // erase the proof; a later Recover can open the same retained run.
            tokio::select! {
                result = control.stopped() => return result,
                _ = slot.changed(), if !slot.transferred() => {},
                _ = supervision.changed() => {},
            }
        }
    }
    if slot.transferred() {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if startup_cleaned(slot, supervision) {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => anyhow::bail!("input startup cleanup remains unconfirmed"),
            _ = slot.changed() => {},
            _ = supervision.changed() => {},
        }
    }
}
