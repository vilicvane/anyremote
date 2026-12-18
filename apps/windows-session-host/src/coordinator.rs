mod startup;
use startup::{
    INPUT_PREPARATION, INSTALLATION, absolute_deadline, activation_cutoff, launch_agent,
    prepared_cutoff, request_provider_connect, require_console_before_connect,
    require_startup_authority, tick_ms, wait_input_prepared, wait_installation,
};

use crate::{
    control_model::{
        ACTIVATION_FILE, Activation, AgentConfig, AgentSignal, INPUT_PREPARATION_FILE, InputBackend,
    },
    journal::{Journal, LaunchRecovery, Phase, require_startable},
    native::{self, Handle},
    provider_model::{Config, Signal},
    provider_receipt,
    startup_policy::{self, StartupPolicy},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_session::{
    LaunchOptions, LockState, Process, ProcessLifetime, Session, SessionChange, SessionObserver,
    TokenPolicy,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{GetCurrentProcess, GetCurrentProcessId, WaitForSingleObject},
};

const STARTUP: Duration = Duration::from_secs(120);
const JOURNAL: &str = "journal.json";

struct Args(BTreeMap<String, OsString>);
impl Args {
    fn parse() -> Result<(String, Self)> {
        let mut all = std::env::args_os().skip(1);
        let command = all
            .next()
            .context("commands: list, start, return, stop, recover, protect-credential")?
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid command"))?;
        let mut values = BTreeMap::new();
        while let Some(flag) = all.next() {
            let flag = flag
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid flag"))?;
            ensure!(flag.starts_with("--"), "unexpected argument");
            let value = if matches!(
                flag.as_str(),
                "--software"
                    | "--desktop"
                    | "--workspace-drag"
                    | "--allow-clipboard-exchange"
                    | "--allow-passkey"
                    | "--allow-app-audio"
                    | "--allow-app-search"
                    | "--allow-launch-by-path"
            ) {
                "true".into()
            } else {
                all.next().context("flag requires a value")?
            };
            ensure!(values.insert(flag, value).is_none(), "duplicate argument");
        }
        Ok((command, Self(values)))
    }
    fn value(&mut self, name: &str) -> Result<OsString> {
        self.0
            .remove(name)
            .with_context(|| format!("{name} is required"))
    }
    fn string(&mut self, name: &str) -> Result<String> {
        self.value(name)?
            .into_string()
            .map_err(|_| anyhow::anyhow!("{name} must be Unicode"))
    }
    fn path(&mut self, name: &str) -> Result<PathBuf> {
        let path = PathBuf::from(self.value(name)?);
        native::no_reparse(&path)?;
        Ok(path)
    }
    fn finish(self) -> Result<()> {
        ensure!(self.0.is_empty(), "unknown arguments: {:?}", self.0.keys());
        Ok(())
    }
}
fn emit(event: &str, value: serde_json::Value) -> Result<()> {
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, &json!({"event":event,"data":value}))?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}
pub fn run() -> Result<()> {
    let (command, mut args) = Args::parse()?;
    if command == "protect-credential" {
        let output = args.path("--output")?;
        args.finish()?;
        native::credential::protect(&output)?;
        return emit("credential_protected", json!({"path":output}));
    }
    native::require_system()?;
    native::enable_session_privileges()?;
    match command.as_str() {
        "list" => {
            args.finish()?;
            let mut sessions = Vec::new();
            for snapshot in anyremote_windows_session::enumerate()? {
                let session = Session::open(snapshot.session_id)?;
                sessions.push(json!({"identity":session.identity(),"snapshot":snapshot}));
            }
            emit("sessions", json!(sessions))
        }
        "start" => start(args),
        "return" | "stop" => {
            let directory = args.path("--run-directory")?;
            args.finish()?;
            let journal = load(&directory)?;
            let mut orphaned_host = None;
            if command == "stop" {
                journal.require_complete()?;
                if !native::process_alive(journal.controller_pid, journal.controller_created_100ns)?
                {
                    let identity = journal.host.as_ref().context("no host was launched")?;
                    let host = Process::open_checked(identity)?;
                    ensure!(host.try_wait()?.is_none(), "host already exited");
                    orphaned_host = Some(host);
                }
            } else {
                ensure!(
                    native::process_alive(
                        journal.controller_pid,
                        journal.controller_created_100ns,
                    )?,
                    "controller exited; use recover"
                );
            }
            let config = agent(&journal);
            let signal = if command == "return" {
                AgentSignal::ReturnRequested
            } else {
                AgentSignal::Stop
            };
            native::signal(native::open_event(&config.event_name(signal), true)?.0)?;
            let mut host_exit_confirmed = false;
            if let Some(host) = orphaned_host {
                ensure!(
                    host.wait(native::CONFIRM)?.is_some(),
                    "recovered host did not confirm exit; APP processes were not terminated"
                );
                host_exit_confirmed = true;
            }
            emit(
                "requested",
                json!({"operation":command,"run_id":journal.run_id,"host_exit_confirmed":host_exit_confirmed}),
            )
        }
        "recover" => {
            let directory = args.path("--run-directory")?;
            args.finish()?;
            recover(&directory)
        }
        _ => bail!("unknown command"),
    }
}
fn load(directory: &Path) -> Result<Journal> {
    native::protected(directory)?;
    let path = directory.join(JOURNAL);
    native::protected(&path)?;
    let journal: Journal = serde_json::from_slice(&native::read(&path, 65536)?)?;
    journal.validate()?;
    ensure!(
        journal.directory == directory,
        "journal belongs to another run directory"
    );
    Ok(journal)
}
fn save(journal: &Journal) -> Result<()> {
    native::journal(&journal.directory.join(JOURNAL), journal)
}
fn phase(journal: &mut Journal, value: Phase) -> Result<()> {
    journal.phase = value;
    save(journal)?;
    emit("phase", json!({"run_id":journal.run_id,"phase":value}))
}
fn agent(journal: &Journal) -> AgentConfig {
    AgentConfig {
        run_id: journal.run_id.clone(),
        generation: journal.generation,
        session: journal.session.clone(),
        controller_pid: journal.controller_pid,
        controller_created_100ns: journal.controller_created_100ns,
        input_backend: journal.input_backend.clone(),
        // This coordinator creates the sole remote-session IDD, independently
        // of whether the host is allowed to expose its desktop as an input view.
        remote_display: Some(crate::control_model::RemoteDisplayAssignment::SingleMonitor),
    }
}

fn receipt_binding(journal: &Journal) -> provider_receipt::Binding {
    provider_receipt::Binding {
        run_id: journal.run_id.clone(),
        generation: journal.generation,
        target_session_id: journal.session.session_id,
        target_logon_time_100ns: journal.session.logon_time_100ns,
        target_authentication_id: journal.session.authentication_id,
        user_sid: journal.session.user_sid.clone(),
        controller_pid: journal.controller_pid,
        controller_created_100ns: journal.controller_created_100ns,
    }
}

fn provider_closed(journal: &Journal) -> Result<bool> {
    let path = journal.directory.join(provider_receipt::FILE_NAME);
    let service = native::account_sid("NT SERVICE\\TermService")?;
    native::protected_writer(&path, Some(&service))?;
    Ok(provider_receipt::read(&path, &receipt_binding(journal))?.is_some())
}

struct Events {
    installation_ready: Handle,
    provider: [Handle; 7],
    agent: [Handle; 8],
}
const PROVIDER: [Signal; 7] = [
    Signal::Connect,
    Signal::Revoke,
    Signal::Ready,
    Signal::DisplayReady,
    Signal::Done,
    Signal::Failed,
    Signal::InputActivity,
];
const AGENT: [AgentSignal; 8] = [
    AgentSignal::Revoke,
    AgentSignal::ReturnRequested,
    AgentSignal::Ready,
    AgentSignal::Cleaned,
    AgentSignal::Stop,
    AgentSignal::StartupClaim,
    AgentSignal::InputPrepared,
    AgentSignal::Activate,
];
fn agent_event_policy(signal: AgentSignal) -> (u32, bool) {
    let access = match signal {
        AgentSignal::Revoke
        | AgentSignal::Stop
        | AgentSignal::StartupClaim
        | AgentSignal::Activate => 0x100000,
        AgentSignal::InputPrepared => 2,
        AgentSignal::ReturnRequested | AgentSignal::Ready | AgentSignal::Cleaned => 0x100002,
    };
    (access, !matches!(signal, AgentSignal::StartupClaim))
}
impl Events {
    fn new(provider: &Config, agent: &AgentConfig, service: &str) -> Result<Self> {
        let installation_ready = native::event(&agent.installation_ready_event_name(), &[], true)?;
        let provider = PROVIDER.map(|s| {
            if s == Signal::InputActivity {
                return native::event(
                    &agent.input_activity_event_name(),
                    &[(service, 0x100000), (&agent.session.user_sid, 2)],
                    false,
                );
            }
            native::event(
                &provider.event_name(s),
                &[(
                    service,
                    match s {
                        Signal::Connect | Signal::Revoke => 0x100000,
                        _ => 2,
                    },
                )],
                true,
            )
        });
        let agent = AGENT.map(|s| {
            let (access, manual_reset) = agent_event_policy(s);
            native::event(
                &agent.event_name(s),
                &[(&agent.session.user_sid, access)],
                manual_reset,
            )
        });
        Ok(Self {
            installation_ready,
            provider: array(provider)?,
            agent: array(agent)?,
        })
    }
    fn p(&self, signal: Signal) -> HANDLE {
        self.provider[PROVIDER.iter().position(|s| *s == signal).unwrap()].0
    }
    fn a(&self, signal: AgentSignal) -> HANDLE {
        self.agent[AGENT.iter().position(|value| *value == signal).unwrap()].0
    }
}
fn array<const N: usize>(values: [Result<Handle>; N]) -> Result<[Handle; N]> {
    Ok(values
        .into_iter()
        .collect::<Result<Vec<_>>>()?
        .try_into()
        .unwrap_or_else(|_| unreachable!()))
}

fn start(mut args: Args) -> Result<()> {
    let session_id: u32 = args.string("--session-id")?.parse()?;
    let directory = args.path("--run-directory")?;
    let provider = args.path("--provider")?;
    let host = args.path("--host")?;
    let identity = args.path("--identity")?;
    let launchers = args.path("--launchers")?;
    let credential = args.path("--credential-file")?;
    let user_name = args.string("--user")?;
    let domain = args.string("--domain")?;
    let listen = args.string("--listen")?;
    let _: std::net::SocketAddr = listen.parse()?;
    let software = args.0.remove("--software").is_some();
    let desktop = args.0.remove("--desktop").is_some();
    let workspace_drag = args.0.remove("--workspace-drag").is_some();
    ensure!(
        !workspace_drag || desktop,
        "--workspace-drag requires --desktop"
    );
    let clipboard_exchange = args.0.remove("--allow-clipboard-exchange").is_some();
    let passkey = args.0.remove("--allow-passkey").is_some();
    let app_audio = args.0.remove("--allow-app-audio").is_some();
    let app_search = args.0.remove("--allow-app-search").is_some();
    let launch_by_path = args.0.remove("--allow-launch-by-path").is_some();
    let microphone_endpoint = args.0.remove("--virtual-microphone-endpoint");
    if let Some(endpoint) = &microphone_endpoint {
        let id = endpoint
            .to_str()
            .context("render endpoint ID must be Unicode")?;
        ensure!(
            !id.is_empty() && id.len() <= 2048 && !id.contains('\0'),
            "invalid render endpoint ID"
        );
    }
    let input_backend = match args.0.remove("--input-broker") {
        Some(path) => {
            ensure!(desktop, "--input-broker requires --desktop");
            let installed_broker = PathBuf::from(path);
            native::protected(&installed_broker)?;
            native::no_reparse(&installed_broker)?;
            ensure!(
                installed_broker.is_file(),
                "installed input broker is not a file"
            );
            InputBackend::DesktopHigh { installed_broker }
        }
        None => InputBackend::MediumOnly,
    };
    let text_service = args.0.remove("--text-service").map(PathBuf::from);
    let state_directory = args.0.remove("--state-directory").map(PathBuf::from);
    let server_name = args.0.remove("--server-name");
    args.finish()?;
    if let Some(path) = &text_service {
        native::protected(path)?;
        ensure!(path.is_file(), "text service must be an existing DLL file");
    }
    if let Some(dir) = &state_directory {
        native::no_reparse(dir)?;
        ensure!(
            dir.is_dir(),
            "state directory must be an existing directory"
        );
    }
    if let Some(name) = &server_name {
        let text = name.to_str().context("server name must be Unicode")?;
        ensure!(
            !text.trim().is_empty() && text.len() <= 128 && !text.chars().any(char::is_control),
            "invalid server name"
        );
    }
    let session = Session::open(session_id)?;
    let original = session.read()?;
    require_startable(&original)?;
    let sid = &session.identity().user_sid;
    ensure!(
        native::account_sid(&format!("{domain}\\{user_name}"))? == *sid,
        "configured credentials name a different session user"
    );
    native::protected(&credential)?;
    let service = native::account_sid("NT SERVICE\\TermService")?;
    native::grant_controller_queries(&service, sid)?;
    native::create_directory(&directory, &native::file_acl(&[&service, sid], true))?;
    // SAFETY: The current pseudo handle is borrowed only for its creation time.
    let (pid, created) = unsafe {
        (
            GetCurrentProcessId(),
            native::process_created(GetCurrentProcess())?,
        )
    };
    let mut journal = Journal {
        run_id: native::uuid()?,
        generation: native::now_100ns(),
        session: session.identity().clone(),
        original,
        controller_pid: pid,
        controller_created_100ns: created,
        input_backend,
        activation_may_have_been_sent: false,
        activation_deadline_tick_ms: 0,
        admitted_connect_time_100ns: 0,
        directory: directory.clone(),
        host: None,
        phase: Phase::Prepared,
        provider_requested: false,
        agent_launch_requested: false,
        launch_recovery: LaunchRecovery::Clear,
        agent_cleaned: false,
        provider_done: false,
        local_takeover: false,
        handoff_ambiguous: false,
        console_restored: false,
        failure: None,
    };
    save(&journal)?;
    let config = Config {
        run_id: journal.run_id.clone(),
        generation: journal.generation,
        target_session_id: session_id,
        target_logon_time_100ns: journal.session.logon_time_100ns,
        target_authentication_id: journal.session.authentication_id,
        user_sid: sid.clone(),
        user_name,
        domain,
        credential_file: directory.join("credential.bin"),
        controller_pid: pid,
        controller_created_100ns: created,
    };
    config.validate().map_err(anyhow::Error::msg)?;
    let agent = agent(&journal);
    for (source, name, readers, max) in [
        (
            provider,
            "anyremote_windows_session_provider.dll",
            vec![service.as_str()],
            256 * 1024 * 1024,
        ),
        (
            host,
            "anyremote-windows-host.exe",
            vec![sid.as_str()],
            256 * 1024 * 1024,
        ),
        (
            std::env::current_exe()?,
            "anyremote-windows-session-host.exe",
            vec![sid.as_str()],
            256 * 1024 * 1024,
        ),
        (identity, "server.json", vec![sid.as_str()], 65536),
        (launchers, "launchers.json", vec![sid.as_str()], 65536),
        (credential, "credential.bin", vec![service.as_str()], 65536),
    ] {
        native::new_file(
            &directory.join(name),
            &native::read(&source, max)?,
            &native::file_acl(&readers, false),
        )?;
    }
    native::new_file(
        &directory.join("connection.json"),
        &serde_json::to_vec_pretty(&config)?,
        &native::file_acl(&[&service], false),
    )?;
    native::new_file(
        &directory.join("agent.json"),
        &serde_json::to_vec_pretty(&agent)?,
        &native::file_acl(&[sid], false),
    )?;
    native::new_file(
        &directory.join(provider_receipt::FILE_NAME),
        &[],
        &format!("O:SYG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x12019f;;;{service})"),
    )?;
    native::create_directory(
        &directory.join("host-logs"),
        &format!("O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{sid})"),
    )?;
    let mut preparation = matches!(journal.input_backend, InputBackend::DesktopHigh { .. })
        .then(|| native::PreparationReceipt::create(&directory.join(INPUT_PREPARATION_FILE), sid))
        .transpose()?;
    let events = Events::new(&config, &agent, &service)?;
    let mut observer = None;
    let mut host = None;
    let result = (|| -> Result<()> {
        let installation_deadline = Instant::now() + INSTALLATION;
        emit(
            "prepared",
            json!({"run_id":journal.run_id,"directory":directory,"provider_dll":directory.join("anyremote_windows_session_provider.dll"),"provider_record":directory.join("provider-install.json"),"controller_pid":pid,"session_id":session_id,"generation":journal.generation,"installation_ready_event":agent.installation_ready_event_name(),"installation_deadline_100ns":absolute_deadline(installation_deadline)}),
        )?;
        wait_installation(&events, installation_deadline)?;
        // No WTS observer or host spans the installer's service reload.
        let session = Session::open_checked(&journal.session)?;
        let post_installation = session.read()?;
        require_startable(&post_installation)?;
        let high = matches!(journal.input_backend, InputBackend::DesktopHigh { .. });
        if high {
            ensure!(
                post_installation.is_console(),
                "High consent requires the original local console"
            );
        }
        observer = Some(session.observe()?);
        let observer = observer.as_ref().expect("observer installed");
        let mut startup = StartupPolicy::new(journal.session.clone(), post_installation);
        let mut launch = LaunchOptions::new(directory.join("anyremote-windows-host.exe"));
        launch.create_no_window = true;
        launch.token_policy = if high {
            TokenPolicy::RequireNonElevated
        } else {
            TokenPolicy::RequireNonElevatedUiAccess
        };
        launch.args = vec![
            "--identity".into(),
            directory.join("server.json").into(),
            "--launchers".into(),
            directory.join("launchers.json").into(),
            "--session-control".into(),
            directory.join("agent.json").into(),
            "--listen".into(),
            listen.into(),
            "--log-directory".into(),
            directory.join("host-logs").into(),
        ];
        if software {
            launch.args.push("--software".into());
        }
        if desktop {
            launch.args.push("--desktop".into());
        }
        if workspace_drag {
            launch.args.push("--workspace-drag".into());
        }
        if clipboard_exchange {
            launch.args.push("--allow-clipboard-exchange".into());
        }
        if passkey {
            launch.args.push("--allow-passkey".into());
        }
        if app_audio {
            launch.args.push("--allow-app-audio".into());
        }
        if app_search {
            launch.args.push("--allow-app-search".into());
        }
        if launch_by_path {
            launch.args.push("--allow-launch-by-path".into());
        }
        if let Some(endpoint) = microphone_endpoint {
            launch
                .args
                .extend(["--virtual-microphone-endpoint".into(), endpoint]);
        }
        if let Some(path) = text_service {
            // TIP registration names this exact installed path; never copy or install it here.
            launch.args.extend(["--text-service".into(), path.into()]);
        }
        if let Some(dir) = state_directory {
            launch.args.extend(["--state-directory".into(), dir.into()]);
        }
        if let Some(name) = server_name {
            launch.args.extend(["--server-name".into(), name]);
        }
        let prepared_cutoff = if high {
            launch_agent(&mut journal, &events, &session, &launch, &mut host)?;
            phase(&mut journal, Phase::PreparingInput)?;
            let preparation_deadline = Instant::now() + INPUT_PREPARATION;
            emit(
                "input_preparing",
                json!({"run_id":journal.run_id,"input_prepared_deadline_100ns":absolute_deadline(preparation_deadline)}),
            )?;
            let receipt = wait_input_prepared(
                &journal,
                &events,
                observer,
                host.as_ref().unwrap(),
                preparation_deadline,
                preparation
                    .as_mut()
                    .expect("High receipt retained before host launch"),
            )?;
            Some(prepared_cutoff(receipt.activate_by_tick_ms, tick_ms())?)
        } else {
            None
        };
        if high {
            require_console_before_connect(&journal, &events, host.as_ref().unwrap())?;
        }
        let activation_deadline = activation_cutoff(tick_ms(), prepared_cutoff);
        let connect_deadline =
            Instant::now() + Duration::from_millis(activation_deadline.saturating_sub(tick_ms()));
        request_provider_connect(&mut journal, &events, host.as_ref(), activation_deadline)?;
        emit(
            "connecting",
            json!({"run_id":journal.run_id,"handoff_deadline_100ns":absolute_deadline(connect_deadline)}),
        )?;
        let authorized = wait_start(
            &mut journal,
            &events,
            observer,
            &mut startup,
            host.as_ref(),
            connect_deadline,
        )?;
        ensure!(
            poll_startup(&mut journal, &events, observer, &mut startup)? && startup.can_launch(),
            "remote state changed before host admission"
        );
        ensure!(
            tick_ms() < activation_deadline,
            "handoff admission cutoff expired"
        );
        if high {
            let snapshot = authorized.read()?;
            ensure!(
                startup_policy::remote_unlocked(&snapshot),
                "activation requires an unlocked remote connection"
            );
            journal.activation_may_have_been_sent = true;
            journal.activation_deadline_tick_ms = activation_deadline;
            journal.admitted_connect_time_100ns = snapshot.connect_time_100ns;
            phase(&mut journal, Phase::ActivatingAgent)?;
            let activation = Activation {
                run_id: journal.run_id.clone(),
                generation: journal.generation,
                host: host.as_ref().unwrap().identity().clone(),
                admitted_connect_time_100ns: journal.admitted_connect_time_100ns,
                activate_by_tick_ms: activation_deadline,
            };
            native::new_file(
                &directory.join(ACTIVATION_FILE),
                &serde_json::to_vec_pretty(&activation)?,
                &native::file_acl(&[sid], false),
            )?;
            ensure!(
                poll_startup(&mut journal, &events, observer, &mut startup)?
                    && startup.can_launch(),
                "remote state changed while persisting activation"
            );
            ensure!(
                !signaled(host.as_ref().unwrap().handle())?
                    && !signaled(events.a(AgentSignal::ReturnRequested))?,
                "host canceled before Activate"
            );
            ensure!(
                authorized.read()?.connect_time_100ns == journal.admitted_connect_time_100ns
                    && tick_ms() < activation_deadline,
                "activation epoch or cutoff changed"
            );
            require_startup_authority(&events, host.as_ref())?;
            ensure!(tick_ms() < activation_deadline, "Activate cutoff expired");
            native::signal(events.a(AgentSignal::Activate))?;
        } else {
            launch_agent(&mut journal, &events, &authorized, &launch, &mut host)?;
        }
        let host = host.as_ref().expect("host retained");
        let ready_deadline = Instant::now() + STARTUP;
        emit(
            "agent_starting",
            json!({"run_id":journal.run_id,"ready_deadline_100ns":absolute_deadline(ready_deadline)}),
        )?;
        wait_agent_ready(&mut journal, &events, observer, host, ready_deadline)?;
        phase(&mut journal, Phase::Active)?;
        emit(
            "ready",
            json!({"run_id":journal.run_id,"host":journal.host,"listen_ready":true}),
        )?;
        loop {
            match native::wait(
                &[
                    events.a(AgentSignal::ReturnRequested),
                    events.p(Signal::Done),
                    events.p(Signal::Failed),
                    host.handle(),
                    observer.event(),
                    events.a(AgentSignal::Revoke),
                ],
                None,
            )? {
                0 => break,
                1 => {
                    ensure!(
                        provider_closed(&journal)?,
                        "provider Done has no matching durable Close receipt"
                    );
                    journal.provider_done = true;
                    save(&journal)?;
                    break;
                }
                2 => bail!("provider reported failure; native closure not yet proven"),
                3 => bail!("host exited without a cleanup confirmation"),
                4 => {
                    if changed(&mut journal, observer)? {
                        break;
                    }
                }
                5 => break,
                _ => unreachable!(),
            }
        }
        restore(&session, observer, &mut journal, Some(&events), Some(host))?;
        emit(
            "returned",
            json!({"run_id":journal.run_id,"local_takeover":journal.local_takeover,"host_alive":host.try_wait()?.is_none(),"stop_required":true}),
        )?;
        // Keep read-only host queries alive after return until an explicit local stop.
        native::wait(&[events.a(AgentSignal::Stop), host.handle()], None)?;
        native::signal(events.a(AgentSignal::Stop))?;
        ensure!(
            host.wait(native::CONFIRM)?.is_some(),
            "host did not stop; APP processes were not terminated"
        );
        Ok(())
    })();
    if let Err(error) = &result {
        let _ = native::signal(events.a(AgentSignal::Revoke));
        // Keep exact process/event handles while H settles. A late Cleaned must
        // become durable before Stop can let the last event handles disappear.
        let cleanup = wait_agent_cleaned(
            &mut journal,
            events.a(AgentSignal::Revoke),
            events.a(AgentSignal::Cleaned),
            host.as_ref(),
        );
        let cleanup_observation_error =
            record_start_failure(&mut journal, error, || cleanup.map(|()| true));
        if journal.agent_cleaned && cleanup_observation_error.is_none() {
            let _ = native::signal(events.a(AgentSignal::Stop));
            if let Some(host) = &host {
                // Failure never grants permission to terminate a live host.
                let stopped = (|| -> Result<()> {
                    ensure!(
                        host.wait(native::CONFIRM)?.is_some(),
                        "host Stop deadline expired"
                    );
                    Ok(())
                })();
                if let Err(stop) = stopped {
                    emit(
                        "host_stop_unconfirmed",
                        json!({"run_id":journal.run_id,"error":stop.to_string()}),
                    )?;
                }
            }
        }
        if (!journal.agent_launch_requested || journal.agent_cleaned)
            && journal.provider_requested
            && journal.require_automatic_return().is_ok()
        {
            let _ = native::signal(events.p(Signal::Revoke));
        }
        save(&journal)?;
        emit(
            "pending",
            json!({"run_id":journal.run_id,"reason":journal.failure,"cleanup_observation_error":cleanup_observation_error}),
        )?;
    }
    if let Some(observer) = &mut observer {
        let _ = observer.shutdown(Duration::from_secs(2));
    }
    result
}

fn wait_agent_cleaned(
    journal: &mut Journal,
    revoke: HANDLE,
    cleaned: HANDLE,
    host: Option<&Process>,
) -> Result<()> {
    journal.require_launch_settled()?;
    if !journal.agent_launch_requested || journal.agent_cleaned {
        return Ok(());
    }
    phase(journal, Phase::CleaningAgent)?;
    native::signal(revoke)?;
    await_agent_cleaned(
        cleaned,
        host.map(Process::handle),
        Instant::now() + native::CONFIRM,
    )?;
    journal.agent_cleaned = true;
    if let Err(error) = save(journal) {
        journal.agent_cleaned = false;
        return Err(error);
    }
    Ok(())
}

fn await_agent_cleaned(cleaned: HANDLE, host: Option<HANDLE>, deadline: Instant) -> Result<()> {
    let mut wait = vec![cleaned];
    wait.extend(host);
    native::wait(&wait, Some(deadline))?;
    // Check Cleaned after any wake, including simultaneous process exit.
    ensure!(
        signaled(cleaned)?,
        "host exited without confirming combined input/text cleanup"
    );
    Ok(())
}

fn record_start_failure(
    journal: &mut Journal,
    error: &anyhow::Error,
    observe_cleaned: impl FnOnce() -> Result<bool>,
) -> Option<String> {
    let mut cleanup_observation_error = None;
    if journal.agent_launch_requested
        && !journal.agent_cleaned
        && journal.launch_recovery == LaunchRecovery::Clear
    {
        // The caller retains this run's freshly created manual-reset event.
        // A host signal before exit remains observable after the process wait
        // reports exit; neither that exit nor a missing signal proves cleanup.
        match observe_cleaned() {
            Ok(true) => journal.agent_cleaned = true,
            Ok(false) => (),
            Err(error) => cleanup_observation_error = Some(format!("{error:#}")),
        }
    }
    let mut reason = format!("{error:#}");
    if let Some(diagnostic) = &cleanup_observation_error {
        reason.push_str(&format!(
            "; observing host cleanup confirmation failed: {diagnostic}"
        ));
    }
    journal.fail(reason);
    cleanup_observation_error
}

fn wait_start(
    journal: &mut Journal,
    events: &Events,
    observer: &SessionObserver,
    policy: &mut StartupPolicy,
    host: Option<&Process>,
    deadline: Instant,
) -> Result<Session> {
    loop {
        ensure!(
            Instant::now() < deadline,
            "provider setup confirmation deadline expired"
        );
        if let Some(host) = host {
            ensure!(
                !signaled(host.handle())?,
                "prepared host exited during handoff"
            );
        }
        if !poll_startup(journal, events, observer, policy)? {
            continue;
        }
        if policy.ready() && policy.display_ready() && journal.phase == Phase::Connecting {
            phase(journal, Phase::ProviderReady)?;
        }
        if policy.can_launch() {
            // Reopen the full SID/LUID/logon identity after the connection transfer.
            // WTS calls may dispatch notifications: consume them again before admission.
            let revision = observer.revision();
            let session = Session::open_checked(&journal.session)?;
            policy.verify_identity(session.identity());
            let snapshot = session.read()?;
            policy.observe(&SessionChange {
                revision,
                snapshot: snapshot.clone(),
                causes: Default::default(),
            });
            persist_startup_facts(journal, policy)?;
            emit(
                "startup_identity_checked",
                json!({"run_id":journal.run_id,"phase":journal.phase,"revision":revision,"snapshot":snapshot,"policy":policy}),
            )?;
            if !poll_startup(journal, events, observer, policy)? {
                continue;
            }
            if policy.can_launch()
                && observer.revision() == revision
                && startup_policy::remote_unlocked(&snapshot)
            {
                return Ok(session);
            }
            // A concurrent observation changed the basis of the full check.
            // Revalidate immediately only if it supplied another admissible state.
            if policy.can_launch() {
                continue;
            }
        }
        let mut handles = vec![
            events.p(Signal::Done),
            events.p(Signal::Failed),
            events.a(AgentSignal::Revoke),
            events.a(AgentSignal::ReturnRequested),
            observer.event(),
        ];
        handles.push(events.a(AgentSignal::Stop));
        if let Some(host) = host {
            handles.push(host.handle());
        }
        if !policy.ready() {
            handles.push(events.p(Signal::Ready));
        }
        if !policy.display_ready() {
            handles.push(events.p(Signal::DisplayReady));
        }
        // Read all signals and observations on waking; an already-set Ready must
        // never bypass a simultaneous cancellation or consume a refresh hint.
        native::wait(&handles, Some(deadline)).with_context(|| {
            format!(
                "waiting for provider setup during {:?}: {policy:?}",
                journal.phase
            )
        })?;
    }
}

fn signaled(handle: HANDLE) -> Result<bool> {
    // SAFETY: Caller retains this event or process handle through the nonblocking query.
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(windows::core::Error::from_thread().into()),
    }
}

fn wait_agent_ready(
    journal: &mut Journal,
    events: &Events,
    observer: &SessionObserver,
    host: &Process,
    deadline: Instant,
) -> Result<()> {
    let mut ready = false;
    loop {
        ensure!(Instant::now() < deadline, "host readiness deadline expired");
        let revision = observer.revision();
        // A host has been created, so setup lock transitions no longer apply.
        // Consume native causes before treating simultaneous network Ready as success.
        ensure!(
            !changed(journal, observer)?,
            "session authority changed while waiting for host Ready"
        );
        for (handle, reason) in [
            (events.p(Signal::Done), "provider closed"),
            (events.p(Signal::Failed), "provider failed"),
            (events.a(AgentSignal::Revoke), "input revoked"),
            (
                events.a(AgentSignal::ReturnRequested),
                "local return requested",
            ),
            (events.a(AgentSignal::Stop), "local stop requested"),
            (host.handle(), "host exited"),
        ] {
            ensure!(!signaled(handle)?, "{reason} before host Ready");
        }
        ready |= signaled(events.a(AgentSignal::Ready))?;
        if ready {
            match observer.current() {
                Ok(snapshot) => {
                    if observer.revision() != revision {
                        continue;
                    }
                    ensure!(
                        startup_policy::remote_unlocked(&snapshot),
                        "host Ready has no active unlocked remote session"
                    );
                    ensure!(
                        !journal.activation_may_have_been_sent
                            || snapshot.connect_time_100ns == journal.admitted_connect_time_100ns,
                        "host Ready belongs to a later remote connection epoch"
                    );
                    require_startup_authority(events, Some(host))?;
                    return Ok(());
                }
                Err(anyremote_windows_session::Error::StateChanged) => (),
                Err(error) => return Err(error.into()),
            }
        }
        let mut handles = vec![
            events.p(Signal::Done),
            events.p(Signal::Failed),
            events.a(AgentSignal::Revoke),
            events.a(AgentSignal::ReturnRequested),
            events.a(AgentSignal::Stop),
            host.handle(),
            observer.event(),
        ];
        if !ready {
            handles.push(events.a(AgentSignal::Ready));
        }
        native::wait(&handles, Some(deadline))?;
    }
}

fn poll_startup(
    journal: &mut Journal,
    events: &Events,
    observer: &SessionObserver,
    policy: &mut StartupPolicy,
) -> Result<bool> {
    ensure!(!signaled(events.a(AgentSignal::Revoke))?, "startup revoked");
    ensure!(!signaled(events.a(AgentSignal::Stop))?, "startup stopped");
    for (handle, signal) in [
        (events.p(Signal::Done), startup_policy::Signal::Done),
        (events.p(Signal::Failed), startup_policy::Signal::Failed),
        (
            events.a(AgentSignal::ReturnRequested),
            startup_policy::Signal::ReturnRequested,
        ),
        (events.p(Signal::Ready), startup_policy::Signal::Ready),
        (
            events.p(Signal::DisplayReady),
            startup_policy::Signal::DisplayReady,
        ),
    ] {
        if signaled(handle)? {
            policy.signal(signal);
        }
    }
    let mut drained = false;
    for _ in 0..256 {
        match observer.try_recv() {
            Ok(Some(change)) => {
                policy.observe(&change);
                persist_startup_facts(journal, policy)?;
                emit(
                    "session_observed",
                    json!({"run_id":journal.run_id,"phase":journal.phase,"revision":change.revision,"causes":change.causes,"snapshot":change.snapshot,"policy":policy}),
                )?;
            }
            Ok(None) => {
                drained = true;
                break;
            }
            Err(anyremote_windows_session::Error::StateChanged) => {
                policy.invalidate();
                drained = true;
                emit(
                    "session_refreshing",
                    json!({"run_id":journal.run_id,"phase":journal.phase}),
                )?;
                break;
            }
            Err(error) => {
                policy.observation_failed();
                persist_startup_facts(journal, policy)?;
                emit(
                    "session_observation_failed",
                    json!({"run_id":journal.run_id,"phase":journal.phase,"error":error.to_string()}),
                )?;
                return Err(error.into());
            }
        }
    }
    if !drained {
        // Bound one drain so repeated observations cannot starve the setup deadline.
        // Its event remains signaled; the next pass consumes the remaining state.
        policy.invalidate();
    }
    if let Some(reason) = policy.rejection() {
        persist_startup_facts(journal, policy)?;
        emit(
            "startup_rejected",
            json!({"run_id":journal.run_id,"phase":journal.phase,"reason":reason,"policy":policy}),
        )?;
        bail!("provider startup rejected: {reason:?}");
    }
    Ok(drained)
}

fn persist_startup_facts(journal: &mut Journal, policy: &StartupPolicy) -> Result<()> {
    if (policy.local_takeover() && !journal.local_takeover)
        || (policy.ambiguous_handoff() && !journal.handoff_ambiguous)
    {
        journal.local_takeover |= policy.local_takeover();
        journal.handoff_ambiguous |= policy.ambiguous_handoff();
        save(journal)?;
    }
    Ok(())
}
fn record_authority_change(journal: &mut Journal, change: &SessionChange) -> bool {
    journal.local_takeover |= change.causes.local_takeover;
    // Startup notifications never become an exemption after the host launch.
    // A coalesced unlock or unchanged connection epoch cannot erase a lock.
    change.causes.local_takeover
        || change.causes.logoff
        || change.causes.lock
        || (journal.activation_may_have_been_sent
            && (change.causes.remote_disconnect
                || change.snapshot.connect_time_100ns != journal.admitted_connect_time_100ns))
}

fn changed(journal: &mut Journal, observer: &SessionObserver) -> Result<bool> {
    let mut revoked = false;
    let deadline = Instant::now() + native::CONFIRM;
    loop {
        match observer.try_recv() {
            Ok(Some(change)) => {
                revoked |= record_authority_change(journal, &change);
                if revoked {
                    save(journal)?;
                }
                emit(
                    "session_observed",
                    json!({"run_id":journal.run_id,"phase":journal.phase,"revision":change.revision,"causes":change.causes,"snapshot":change.snapshot,"revoke":revoked,"local_takeover":journal.local_takeover}),
                )?;
            }
            Ok(None) => break,
            Err(anyremote_windows_session::Error::StateChanged) => {
                native::wait(&[observer.event()], Some(deadline))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    if revoked {
        save(journal)?;
    }
    Ok(revoked)
}

fn record_failed_launch(journal: &mut Journal, process: &ProcessLifetime) -> Result<()> {
    // Failure to read creation time does not discard the exact native handle.
    // A later in-process exit confirmation remains usable even without a record.
    journal.launch_recovery = process
        .identity()
        .map(LaunchRecovery::Suspended)
        .unwrap_or(LaunchRecovery::Unknown);
    let recorded = save(journal);
    let terminated = process.terminate(1, Duration::from_secs(2));
    if terminated.is_ok() {
        journal.launch_recovery = LaunchRecovery::Clear;
        journal.agent_launch_requested = false;
        save(journal)?;
    }
    recorded?;
    terminated.context("failed suspended launch still has an unconfirmed process lifetime")?;
    Ok(())
}

fn recover_failed_launch(journal: &mut Journal) -> Result<()> {
    match &journal.launch_recovery {
        LaunchRecovery::Clear => return Ok(()),
        LaunchRecovery::Unknown => {
            bail!("launch outcome has no retained pre-resume identity; local recovery is required")
        }
        LaunchRecovery::Suspended(identity) => {
            if let Some(process) = ProcessLifetime::open_checked(identity)? {
                process.terminate(1, Duration::from_secs(2))?;
            }
        }
    }
    // Only the persisted pre-resume case reaches here. A normally running host
    // still requires its explicit Cleaned proof, regardless of process exit.
    journal.launch_recovery = LaunchRecovery::Clear;
    journal.agent_launch_requested = false;
    save(journal)
}
fn confirm(
    observer: &SessionObserver,
    condition: impl Fn(&anyremote_windows_session::SessionSnapshot) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + native::CONFIRM;
    loop {
        match observer.current() {
            Ok(snapshot) if condition(&snapshot) => return Ok(()),
            Ok(_) | Err(anyremote_windows_session::Error::StateChanged) => (),
            Err(error) => return Err(error.into()),
        }
        native::wait(&[observer.event()], Some(deadline))?;
        loop {
            match observer.try_recv() {
                Ok(Some(_)) => (),
                Ok(None) | Err(anyremote_windows_session::Error::StateChanged) => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn restore(
    session: &Session,
    observer: &SessionObserver,
    journal: &mut Journal,
    events: Option<&Events>,
    host: Option<&Process>,
) -> Result<()> {
    journal.require_launch_settled()?;
    // Reopen only existing objects during recovery; missing objects never prove completion.
    let mut retained = Vec::new();
    let config = agent(journal);
    let mut get_agent = |signal| -> Result<HANDLE> {
        if let Some(events) = events {
            return Ok(events.a(signal));
        }
        retained.push(native::open_event(&config.event_name(signal), true)?);
        Ok(retained.last().unwrap().0)
    };
    if journal.agent_launch_requested && !journal.agent_cleaned {
        let revoke = get_agent(AgentSignal::Revoke)?;
        let cleaned = get_agent(AgentSignal::Cleaned)?;
        wait_agent_cleaned(journal, revoke, cleaned, host)?;
    }
    changed(journal, observer)?;
    // There is no cancellable LockWorkStation transaction. New starts reject
    // locked sessions; legacy/anomalous records must await actual local takeover
    // and native provider closure, without initiating a connection or late lock.
    let manual_only = journal.original.lock != LockState::Unlocked;
    if manual_only {
        ensure!(
            journal.local_takeover && session.read()?.is_console(),
            "original lock cannot be restored automatically; return locally before recovery"
        );
    }
    if journal.provider_requested && !journal.provider_done && provider_closed(journal)? {
        journal.provider_done = true;
        save(journal)?;
    }
    if journal.provider_requested && !journal.provider_done {
        journal.require_automatic_return()?;
        phase(journal, Phase::ClosingProvider)?;
        let names: Config = serde_json::from_slice(&native::read(
            &journal.directory.join("connection.json"),
            16384,
        )?)?;
        names.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            names.run_id == journal.run_id
                && names.generation == journal.generation
                && names.target_session_id == journal.session.session_id
                && names.target_logon_time_100ns == journal.session.logon_time_100ns
                && names.target_authentication_id == journal.session.authentication_id
                && names.user_sid == journal.session.user_sid,
            "provider configuration belongs to another run or logon"
        );
        let wait = (|| -> Result<()> {
            let pair;
            let (revoke, done) = if let Some(events) = events {
                (events.p(Signal::Revoke), events.p(Signal::Done))
            } else {
                pair = [
                    native::open_event(&names.event_name(Signal::Revoke), true)?,
                    native::open_event(&names.event_name(Signal::Done), false)?,
                ];
                (pair[0].0, pair[1].0)
            };
            native::signal(revoke)?;
            native::wait(&[done], Some(Instant::now() + Duration::from_secs(35)))?;
            Ok(())
        })();
        // The provider may exit after flushing and before signaling. Its durable
        // Close proof remains authoritative even after all event handles vanish.
        if !provider_closed(journal)? {
            wait?;
            bail!("provider Done has no matching durable Close receipt");
        }
        journal.provider_done = true;
        save(journal)?;
    }
    ensure!(
        !journal.handoff_ambiguous,
        "ambiguous startup handoff: input/provider cleanup may be confirmed, but automatic console or lock restoration is not authorized"
    );
    // Console notifications after our own provider close/console request cannot
    // prove a human takeover. Preserve only the takeover observed before those
    // mutations; our own connection cannot stand in for a local takeover.
    if !journal.provider_requested {
        ensure!(
            session.read()?.is_console(),
            "unstarted provider has no original console confirmation"
        );
        journal.console_restored = true;
    } else if journal.local_takeover {
        ensure!(
            session.read()?.is_console(),
            "local takeover is no longer the console; refusing to override it"
        );
        journal.console_restored = true;
    } else {
        journal.require_automatic_return()?;
        phase(journal, Phase::RestoringConsole)?;
        session.connect_console()?;
        confirm(observer, |s| s.is_console())?;
        journal.console_restored = true;
        save(journal)?;
    }
    journal.require_complete()?;
    journal.failure = None;
    phase(journal, Phase::Complete)
}

fn recover(directory: &Path) -> Result<()> {
    let mut journal = load(directory)?;
    if journal.phase == Phase::Complete {
        return emit("complete", json!({"run_id":journal.run_id}));
    }
    ensure!(
        !native::process_alive(journal.controller_pid, journal.controller_created_100ns)?,
        "original controller is still alive; request return instead"
    );
    if let Err(error) = recover_failed_launch(&mut journal) {
        journal.fail(format!("{error:#}"));
        save(&journal)?;
        return Err(error);
    }
    let session = Session::open_checked(&journal.session)?;
    let mut observer = session.observe()?;
    let host = journal
        .recovery_host()
        .map(Process::open_checked)
        .transpose();
    let result = match host {
        Ok(host) => restore(&session, &observer, &mut journal, None, host.as_ref()),
        Err(error) => Err(error.into()),
    };
    if let Err(error) = &result {
        journal.fail(format!("{error:#}"));
        save(&journal)?;
    }
    let _ = observer.shutdown(Duration::from_secs(2));
    result?;
    // Stopping an already-cleaned host is separate from proving restoration. A
    // process-query failure here must not undo the completed restoration facts.
    let host_alive = journal
        .host
        .as_ref()
        .map(|host| native::process_alive(host.pid, host.creation_time_100ns))
        .transpose();
    let (host_stop_required, host_status_error) = match host_alive {
        Ok(alive) => (Some(alive.unwrap_or(false)), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    emit(
        "recovered",
        json!({"run_id":journal.run_id,"host_stop_required":host_stop_required,"host_status_error":host_status_error}),
    )
}

#[cfg(test)]
mod tests;
