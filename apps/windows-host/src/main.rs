//! Explicit-target Windows host for AnyRemote sessions.

#[cfg(windows)]
mod applications;
#[cfg(windows)]
mod attachment;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../windows-input-broker/src/bootstrap.rs"]
mod broker_bootstrap;
#[cfg(windows)]
mod broker_launch;
#[cfg(windows)]
// Shared private source also exposes the helper endpoint's operations.
#[allow(dead_code)]
#[path = "../../windows-input-broker/src/peer.rs"]
mod broker_peer;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../windows-input-broker/src/protocol.rs"]
mod broker_protocol;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../windows-input-broker/src/transport.rs"]
mod broker_transport;
#[cfg(windows)]
mod compositor;
#[cfg(windows)]
mod desktop_stream;
#[cfg(windows)]
mod encoder_worker;
#[cfg(windows)]
mod family;
#[cfg(windows)]
mod fixture;
#[cfg(windows)]
mod input_broker;
#[cfg(windows)]
mod logging;
#[cfg(windows)]
mod media_delivery;
#[cfg(windows)]
mod media_ipc;
#[cfg(windows)]
mod media_process;
#[cfg(windows)]
mod media_stream;
#[cfg(windows)]
mod media_worker;
#[cfg(windows)]
mod monitor_media;
#[cfg(windows)]
mod native;
#[cfg(windows)]
mod network;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
mod text;
#[cfg(windows)]
mod text_fixture;
#[cfg(windows)]
mod window_stream;
#[cfg(windows)]
mod windows_session;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::io::Write;
    let mut logs = None;
    match run(&mut logs) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // Keep redirected native handles alive until the terminal error is
            // written. Result's default Termination reports only after locals drop.
            let _ = writeln!(std::io::stderr().lock(), "Error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run(logs: &mut Option<logging::Logs>) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use std::{net::SocketAddr, path::PathBuf};
    let mut args = std::env::args().skip(1);
    if std::env::args().nth(1).as_deref() == Some("--app-fixture") {
        ensure!(
            std::env::args().len() == 2,
            "--app-fixture takes no arguments"
        );
        let name = format!(
            "anyremote-app-fixture-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        *logs = Some(logging::Logs::open(&std::env::temp_dir().join(name))?);
        return fixture::Fixture::run_standalone();
    }
    if std::env::args().nth(1).as_deref() == Some("--text-fixture") {
        ensure!(
            std::env::args().len() == 2,
            "--text-fixture takes no arguments"
        );
        return text_fixture::run();
    }
    // Private stdin/stdout worker: it never loads a QUIC identity or owns input.
    if std::env::args().nth(1).as_deref() == Some("--media-worker") {
        args.next();
        let mut software = false;
        let mut diagnostics = false;
        for arg in args {
            match arg.as_str() {
                "--software" => software = true,
                "--diagnostics" => diagnostics = true,
                _ => anyhow::bail!("unknown media worker argument"),
            }
        }
        return media_worker::run(software, diagnostics);
    }
    let mut listen: SocketAddr = "127.0.0.1:4433".parse()?;
    let mut identity: Option<PathBuf> = None;
    let mut log_directory: Option<PathBuf> = None;
    let mut input_broker: Option<PathBuf> = None;
    let mut settings = runtime::Settings {
        windows: Vec::new(),
        app_windows: Vec::new(),
        fixture: false,
        software: false,
        desktop: false,
        text_service: None,
        launchers: None,
        session_control: None,
        input_broker: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => {
                listen = args
                    .next()
                    .context("--listen needs ADDRESS:PORT")?
                    .parse()?
            }
            "--identity" => {
                identity = Some(args.next().context("--identity needs server.json")?.into())
            }
            "--window" => {
                let hwnd = args.next().context("--window needs a decimal HWND")?;
                settings.windows.push(hwnd.parse()?);
            }
            "--app-window" => {
                settings.app_windows.push(
                    args.next()
                        .context("--app-window needs a decimal HWND")?
                        .parse()?,
                );
            }
            "--fixture" => settings.fixture = true,
            "--software" => settings.software = true,
            "--desktop" => settings.desktop = true,
            "--input-broker" => {
                ensure!(
                    input_broker.is_none(),
                    "--input-broker may be specified once"
                );
                input_broker = Some(
                    args.next()
                        .context("--input-broker needs an installed executable path")?
                        .into(),
                );
            }
            "--text-service" => {
                settings.text_service = Some(PathBuf::from(
                    args.next()
                        .context("--text-service needs a registered TIP DLL path")?,
                ));
            }
            "--launchers" => {
                settings.launchers =
                    Some(args.next().context("--launchers needs a JSON file")?.into())
            }
            "--session-control" => {
                settings.session_control = Some(
                    args.next()
                        .context("--session-control needs a JSON file")?
                        .into(),
                )
            }
            "--log-directory" => {
                log_directory = Some(
                    args.next()
                        .context("--log-directory needs a directory")?
                        .into(),
                )
            }
            "--init-identities" => {
                let path = PathBuf::from(
                    args.next()
                        .context("--init-identities needs a new directory")?,
                );
                anyremote_session::generate_identity_pair(&path)?;
                println!(
                    "{}",
                    serde_json::json!({"event":"identities_created","directory":path})
                );
                return Ok(());
            }
            _ => anyhow::bail!(
                "usage: --listen ADDRESS:PORT --identity server.json [--window HWND | --app-window HWND]... [--launchers JSON] [--desktop [--input-broker INSTALLED_EXE]] [--session-control JSON] [--log-directory DIR] [--fixture] [--software] [--text-service TIP_DLL]; or --init-identities NEW_DIRECTORY; or --text-fixture"
            ),
        }
    }
    *logs = log_directory
        .as_deref()
        .map(logging::Logs::open)
        .transpose()?;
    let mut startup_cleanup =
        windows_session::StartupCleanup::new(settings.session_control.as_deref())
            .context("establish no-input startup cleanup authority")?;
    ensure!(
        input_broker.is_none() || settings.desktop,
        "--input-broker requires explicit --desktop authorization"
    );
    ensure!(
        input_broker.is_none() || settings.session_control.is_none(),
        "High input is not yet integrated with coordinated session cleanup"
    );
    ensure!(
        settings.windows.len() + settings.app_windows.len() <= 64,
        "at most 64 explicitly authorized windows are supported"
    );
    let identity = anyremote_session::Identity::load(
        &identity.context("--identity server.json is required")?,
    )?;
    // Complete fallible local setup before a native actor needs shutdown.
    let tokio = tokio::runtime::Runtime::new()?;
    if let Some(path) = input_broker {
        settings.input_broker = Some(tokio.block_on(async {
            input_broker::InputBroker::start(
                broker_launch::launch(path).await?,
                windows_session::LOCAL_GENERATION,
            )
            .await
        })?);
    }
    let (ready, result) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("anyremote-windows".into())
        .spawn(move || runtime::run(settings, ready))?;
    let bridge = match result.recv() {
        Ok(Ok(bridge)) => bridge,
        Ok(Err(error)) => return Err(join_failed_startup(thread, Some(error))),
        Err(_) => return Err(join_failed_startup(thread, None)),
    };
    let result = tokio.block_on(async {
        let result = match anyremote_session::Server::bind(listen, &identity) {
            Ok(server) => {
                // From this point the runtime exclusively proves input cleanup.
                startup_cleanup.disarm();
                network::serve(server, bridge.clone()).await
            }
            Err(error) => Err(error),
        };
        let _ = bridge.send(runtime::Message::Stop).await;
        result
    });
    let cleanup = thread
        .join()
        .map_err(|_| anyhow::anyhow!("Windows host thread panicked"))
        .and_then(|result| result);
    complete_runtime(result, cleanup)
}

#[cfg(windows)]
fn complete_runtime(result: anyhow::Result<()>, cleanup: anyhow::Result<()>) -> anyhow::Result<()> {
    match (result, cleanup) {
        (Err(primary), Err(cleanup)) => {
            Err(primary.context(format!("native teardown also failed: {cleanup:#}")))
        }
        (Err(primary), Ok(())) => Err(primary),
        (Ok(()), cleanup) => cleanup,
    }
}

#[cfg(windows)]
fn join_failed_startup(
    thread: std::thread::JoinHandle<anyhow::Result<()>>,
    reported: Option<anyhow::Error>,
) -> anyhow::Error {
    // An error sent through Ready can precede native teardown. Wait before the
    // startup guard or redirected logs drop; no network request was admitted.
    match (reported, thread.join()) {
        (Some(error), Ok(_)) => error,
        (None, Ok(Err(error))) => {
            error.context("Windows host initialization stopped before readiness")
        }
        (None, Ok(Ok(()))) => {
            anyhow::anyhow!("Windows host initialization stopped before readiness")
        }
        (reported, Err(_)) => reported
            .unwrap_or_else(|| {
                anyhow::anyhow!("Windows host initialization stopped before readiness")
            })
            .context("Windows host initialization thread panicked during teardown"),
    }
}

#[cfg(all(windows, test))]
mod startup_tests;

#[cfg(not(windows))]
fn main() {
    eprintln!("anyremote-windows-host requires Windows 11");
}
