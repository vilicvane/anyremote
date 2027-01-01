//! Explicit-target Windows host for AnyRemote sessions.

#[cfg(windows)]
mod app_identity;
#[cfg(windows)]
mod applications;
#[cfg(windows)]
mod attachment;
#[cfg(windows)]
mod audio;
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
mod capture_child;
#[cfg(windows)]
mod compositor;
#[cfg(windows)]
mod desktop_stream;
#[cfg(windows)]
mod direct_drop;
#[cfg(windows)]
mod encoder_worker;
#[cfg(windows)]
mod family;
#[cfg(windows)]
mod fixture;
#[cfg(windows)]
mod input_broker;
#[cfg(windows)]
mod local_executable;
#[cfg(windows)]
mod logging;
#[cfg(windows)]
mod loopback_rdp;
#[cfg(windows)]
mod microphone;
#[cfg(windows)]
pub(crate) use logging::diagnostic;
#[cfg(windows)]
mod cursor;
#[cfg(windows)]
mod media_controls;
#[cfg(windows)]
mod media_delivery;
#[cfg(windows)]
mod media_heartbeat;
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
mod notifications;
#[cfg(windows)]
mod passkey_bridge;
#[cfg(windows)]
mod power;
#[cfg(windows)]
mod remote_display;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
mod server_state;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod service_exclusive;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod text;
#[cfg(windows)]
mod text_fixture;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod tray_wgc;
#[cfg(windows)]
mod uac_bridge;
#[cfg(windows)]
mod window_frame;
#[cfg(windows)]
mod window_icon;
#[cfg(windows)]
mod window_progress;
#[cfg(windows)]
mod window_stream;
#[cfg(windows)]
mod window_thumbnail;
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
    // Ensure every host thread (runtime, tray, text, cursor, capture) defaults
    // to physical pixels on mixed-DPI / high-DPI monitors instead of 96-DPI
    // virtualization. Individual scopes can still override per thread.
    // SAFETY: standard process-wide Win32 DPI awareness initialization at startup.
    unsafe {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let mut args = std::env::args().skip(1);
    if std::env::args().nth(1).as_deref() == Some("--drag-feedback-worker") {
        ensure!(
            std::env::args().len() == 2,
            "drag feedback worker accepts no arguments"
        );
        return media_stream::feedback_worker();
    }
    if std::env::args().nth(1).as_deref() == Some("--catalog-thumbnail-worker") {
        ensure!(
            std::env::args().len() == 2,
            "thumbnail worker accepts no arguments"
        );
        return window_thumbnail::worker_main();
    }
    anyremote_windows_exchange::set_diagnostic_sink(std::sync::Arc::new(|msg| {
        crate::diagnostic!("{msg}");
    }));
    if std::env::args().nth(1).as_deref() == Some("--clipboard-worker") {
        ensure!(
            std::env::args().len() == 2,
            "clipboard worker accepts no arguments"
        );
        return anyremote_windows_exchange::run_clipboard_worker();
    }
    if std::env::args().nth(1).as_deref() == Some("--clipboard-sync-worker") {
        ensure!(
            std::env::args().len() == 2,
            "clipboard sync worker accepts no arguments"
        );
        return anyremote_windows_exchange::run_clipboard_sync_worker();
    }
    if std::env::args().nth(1).as_deref() == Some("--notification-activate-worker") {
        ensure!(
            std::env::args().len() == 2,
            "notification activate worker accepts no arguments"
        );
        return notifications::run_activate_worker();
    }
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
        let mut heartbeat_handle = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--software" => software = true,
                "--diagnostics" => diagnostics = true,
                "--heartbeat-handle" => {
                    heartbeat_handle = Some(
                        args.next()
                            .context("--heartbeat-handle needs a handle integer")?
                            .parse::<usize>()
                            .context("invalid --heartbeat-handle")?,
                    );
                }
                _ => anyhow::bail!("unknown media worker argument"),
            }
        }
        return media_worker::run(software, diagnostics, heartbeat_handle);
    }
    if std::env::args().nth(1).as_deref() == Some("--uac-helper") {
        args.next();
        let mut session_id = None;
        let mut host_pid = None;
        let mut user_sid = None;
        let mut pipe_name = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--session-id" => {
                    session_id = Some(
                        args.next()
                            .context("--session-id needs an integer")?
                            .parse()?,
                    );
                }
                "--host-pid" => {
                    host_pid = Some(args.next().context("--host-pid needs a PID")?.parse()?);
                }
                "--user-sid" => {
                    user_sid = Some(args.next().context("--user-sid needs a SID")?);
                }
                "--pipe" => {
                    pipe_name = Some(args.next().context("--pipe needs a named pipe path")?);
                }
                _ => anyhow::bail!("unknown --uac-helper argument: {arg}"),
            }
        }
        return uac_bridge::run_uac_helper(
            session_id.context("--session-id required")?,
            host_pid.context("--host-pid required")?,
            user_sid.context("--user-sid required")?,
            pipe_name.context("--pipe required")?,
        );
    }
    if std::env::args().nth(1).as_deref() == Some("--service") {
        args.next();
        let mut config_root = service::default_service_root();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config-root" => {
                    config_root =
                        PathBuf::from(args.next().context("--config-root needs a directory")?);
                }
                _ => anyhow::bail!("unknown --service argument: {arg}"),
            }
        }
        return service::run_service_dispatcher(config_root);
    }
    if std::env::args().nth(1).as_deref() == Some("--setup-service") {
        args.next();
        let mut opts = service::SetupOptions {
            config_root: service::default_service_root(),
            owner_sid: String::new(),
            source_bin_dir: None,
            seed_state_dir: None,
            dpapi_credential_file: None,
            enable_rds: false,
        };
        let mut error_file: Option<PathBuf> = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config-root" => {
                    opts.config_root =
                        PathBuf::from(args.next().context("--config-root needs a directory")?);
                }
                "--owner-sid" => {
                    opts.owner_sid = args.next().context("--owner-sid needs a SID")?;
                }
                "--source-bin-dir" => {
                    opts.source_bin_dir = Some(PathBuf::from(
                        args.next().context("--source-bin-dir needs a directory")?,
                    ));
                }
                "--seed-state-dir" => {
                    opts.seed_state_dir = Some(PathBuf::from(
                        args.next().context("--seed-state-dir needs a directory")?,
                    ));
                }
                "--dpapi-credential-file" => {
                    opts.dpapi_credential_file = Some(PathBuf::from(
                        args.next()
                            .context("--dpapi-credential-file needs a file path")?,
                    ));
                }
                "--error-file" => {
                    error_file = Some(PathBuf::from(
                        args.next().context("--error-file needs a file path")?,
                    ));
                }
                "--enable-rds" => opts.enable_rds = true,
                _ => anyhow::bail!("unknown --setup-service argument: {arg}"),
            }
        }
        let result = service::setup_service(opts);
        if let Err(ref error) = result
            && let Some(path) = &error_file
        {
            let _ = std::fs::write(path, format!("{error:#}"));
        }
        return result;
    }
    if std::env::args().nth(1).as_deref() == Some("--reset-service") {
        args.next();
        let mut config_root = service::default_service_root();
        let mut error_file: Option<PathBuf> = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config-root" => {
                    config_root =
                        PathBuf::from(args.next().context("--config-root needs a directory")?);
                }
                "--error-file" => {
                    error_file = Some(PathBuf::from(
                        args.next().context("--error-file needs a file path")?,
                    ));
                }
                _ => anyhow::bail!("unknown --reset-service argument: {arg}"),
            }
        }
        let result = service::reset_service(&config_root);
        if let Err(ref error) = result
            && let Some(path) = &error_file
        {
            let _ = std::fs::write(path, format!("{error:#}"));
        }
        return result;
    }
    if std::env::args().nth(1).as_deref() == Some("--uninstall-service") {
        ensure!(
            std::env::args().len() == 2,
            "--uninstall-service takes no additional arguments"
        );
        return service::uninstall_service();
    }
    let mut listen: SocketAddr = "127.0.0.1:4433".parse()?;
    let mut identity: Option<PathBuf> = None;
    let mut state_directory: Option<PathBuf> = None;
    let mut server_name: Option<String> = None;
    let mut log_directory: Option<PathBuf> = None;
    let mut input_broker: Option<PathBuf> = None;
    let mut settings = runtime::Settings {
        launch_grants: Default::default(),
        windows: Vec::new(),
        app_windows: Vec::new(),
        fixture: false,
        software: false,
        desktop: false,
        workspace_drag: false,
        clipboard_exchange: false,
        passkey: false,
        app_audio: false,
        microphone_endpoint: None,
        audio_input_pipe: None,
        text_service: None,
        launchers: None,
        session_control: None,
        input_broker: input_broker::BrokerSlot::default(),
        trust: None,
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
            "--state-directory" => {
                state_directory = Some(
                    args.next()
                        .context("--state-directory needs a directory")?
                        .into(),
                )
            }
            "--server-name" => {
                server_name = Some(args.next().context("--server-name needs a name")?)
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
            "--workspace-drag" => settings.workspace_drag = true,
            "--allow-app-search" => settings.launch_grants.app_search = true,
            "--allow-launch-by-path" => settings.launch_grants.launch_by_path = true,
            "--allow-clipboard-exchange" => settings.clipboard_exchange = true,
            "--allow-passkey" => settings.passkey = true,
            "--allow-app-audio" => settings.app_audio = true,
            "--virtual-microphone-endpoint" => {
                ensure!(
                    settings.microphone_endpoint.is_none(),
                    "virtual microphone endpoint already supplied"
                );
                let id = args.next().context(
                    "--virtual-microphone-endpoint needs an explicit local render endpoint ID",
                )?;
                ensure!(
                    !id.is_empty() && id.len() <= 2048 && !id.contains('\0'),
                    "invalid render endpoint ID"
                );
                settings.microphone_endpoint = Some(id);
            }
            "--audio-input-pipe" => {
                ensure!(
                    settings.audio_input_pipe.is_none(),
                    "audio input pipe already supplied"
                );
                let pipe = args
                    .next()
                    .context("--audio-input-pipe needs a Session 0 named pipe path")?;
                ensure!(
                    !pipe.is_empty() && pipe.len() <= 512 && !pipe.contains('\0'),
                    "invalid audio input pipe path"
                );
                settings.audio_input_pipe = Some(pipe);
            }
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
                "usage: --listen ADDRESS:PORT --identity server.json [--window HWND | --app-window HWND]... [--launchers JSON] [--allow-app-search] [--allow-launch-by-path] [--desktop [--workspace-drag] [--input-broker INSTALLED_EXE]] [--allow-clipboard-exchange] [--allow-passkey] [--allow-app-audio] [--virtual-microphone-endpoint ENDPOINT_ID] [--session-control JSON] [--log-directory DIR] [--fixture] [--software] [--text-service TIP_DLL]; or --init-identities NEW_DIRECTORY; or --text-fixture"
            ),
        }
    }
    anyhow::ensure!(
        !settings.workspace_drag || settings.desktop,
        "--workspace-drag requires --desktop on an exclusive workspace"
    );
    *logs = log_directory
        .as_deref()
        .map(logging::Logs::open)
        .transpose()?;
    crate::diagnostic!(
        "=== AnyRemote windows-host started pid={} build={} ===",
        std::process::id(),
        env!("ANYREMOTE_BUILD_ID")
    );
    startup::run(
        settings,
        identity,
        state_directory,
        server_name,
        input_broker,
        listen,
    )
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
