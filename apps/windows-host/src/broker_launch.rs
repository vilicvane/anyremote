//! Explicit local elevation, before network or native input admission.
use crate::{broker_bootstrap as bootstrap, broker_peer as peer, broker_transport as transport};
use anyhow::{Context, Result, ensure};
use bootstrap::command_line;
use std::{
    ffi::OsString,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::{Component, Path, PathBuf, Prefix},
    sync::Arc,
    time::Duration,
};

mod supervision;
pub(crate) use supervision::Supervision;
use windows::{
    Win32::{
        Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        },
        UI::{
            Shell::{
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
                ShellExecuteExW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::PCWSTR,
};

pub(crate) struct ConnectedBroker {
    pub peer: Arc<peer::Peer>,
    pub connection: transport::Connection,
    pub revoke: transport::Event,
    pub nonce: String,
    pub login: peer::LinkedLogin,
    pub startup: StartupGuard,
    pub supervision: Supervision,
}

/// Remains armed, with its protected installation lease, through HelloAck and
/// every fallible supervisor construction step in InputBroker::start.
pub(crate) struct StartupGuard {
    revoke: bootstrap::RevokeOnDrop,
    _installed: Arc<peer::InstalledBinary>,
    pub deadline: bootstrap::Deadline,
}
impl StartupGuard {
    pub fn disarm(&mut self) {
        self.revoke.disarm();
    }
}

pub(crate) struct PreparedBroker {
    installed: Arc<peer::InstalledBinary>,
    host: Arc<peer::Peer>,
    bootstrap_peer: Arc<peer::Peer>,
    connection: transport::Connection,
    ready: transport::Event,
    revoke: transport::Event,
    nonce: String,
    guard: StartupGuard,
    coordinated: bool,
    pub activate_by_tick_ms: u64,
    supervision: Supervision,
}

pub(crate) async fn prepare(
    path: PathBuf,
    coordinated: bool,
    supervision: Supervision,
) -> Result<PreparedBroker> {
    let installed = Arc::new(peer::InstalledBinary::open(&path)?);
    let launch_path = shell_path(installed.path())?;
    let host = peer::Peer::current()?;
    peer::verify_medium_host(&host)?;
    let mut bytes = [0_u8; 32];
    // SAFETY: Windows fills this writable buffer using its system CSPRNG.
    unsafe {
        BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()?;
    }
    ensure!(bytes != [0; 32], "random broker nonce is zero");
    let nonce: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let ready =
        transport::Event::create(&nonce, transport::EventKind::Ready, &host.token().logon_sid)?;
    let bootstrap_ready = transport::Event::create(
        &nonce,
        transport::EventKind::BootstrapReady,
        &host.token().logon_sid,
    )?;
    let revoke = transport::Event::create(
        &nonce,
        transport::EventKind::Revoke,
        &host.token().logon_sid,
    )?;
    let mut guard = StartupGuard {
        revoke: bootstrap::RevokeOnDrop::new(revoke.clone()),
        _installed: installed.clone(),
        deadline: bootstrap::Deadline::new(),
    };
    let mut arguments = vec![
        OsString::from("--role"),
        OsString::from("bootstrap"),
        OsString::from("--nonce"),
        OsString::from(&nonce),
        OsString::from("--host-pid"),
        OsString::from(host.identity().pid.to_string()),
        OsString::from("--host-created"),
        OsString::from(host.identity().created_100ns.to_string()),
        OsString::from("--host-image"),
        host.identity().image.clone().into_os_string(),
    ];
    if coordinated {
        arguments.extend(["--preparation".into(), "coordinated".into()]);
    }
    let parameters = command_line(&arguments)?;
    let (send, receive) = tokio::sync::oneshot::channel();
    let protected = installed.clone();
    let fences = (ready.clone(), bootstrap_ready.clone(), revoke.clone());
    supervision.begin(revoke.clone());
    let launch_supervision = supervision.clone();
    let runtime = tokio::runtime::Handle::current();
    let worker = std::thread::Builder::new()
        .name("anyremote-input-elevation".into())
        .spawn(move || {
            // Retain installation/events until Shell returns. A canceled H never
            // sends authenticated StartOwner; exact H/B validation, not continued
            // existence of the event names after this worker exits, fences late consent.
            let _retained = (protected, fences);
            let result = elevate(&launch_path, &parameters);
            let absent = result.as_ref().err().is_some_and(|error| {
                error
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|error| {
                        error.code()
                            == windows::core::HRESULT::from_win32(
                                windows::Win32::Foundation::ERROR_CANCELLED.0,
                            )
                    })
            });
            launch_supervision.shell_finished(result.as_ref().ok().cloned(), absent, &runtime);
            let _ = send.send(result);
        });
    if let Err(error) = worker {
        // This is a proved pre-Shell failure: no closure ever started. Keep
        // other Shell errors unknown unless Windows explicitly reports cancel.
        supervision.shell_finished(None, true, &tokio::runtime::Handle::current());
        return Err(error).context("start local elevation worker");
    }
    // Consent is user-driven. The preparation budget begins after Shell returns.
    let received = if coordinated {
        tokio::time::timeout(Duration::from_secs(300), receive)
            .await
            .context("local High consent timed out")?
    } else {
        receive.await
    };
    let process = received.context("local elevation worker failed")??;
    let bootstrap_peer = peer::Peer::from_retained_handle(process)?;
    ensure!(
        !supervision.is_cancelled(),
        "local input preparation was cancelled"
    );
    guard.deadline = bootstrap::Deadline::new();
    let deadline = guard.deadline;
    installed.verify_process(&bootstrap_peer)?;
    peer::verify_linked_pair(&host, &bootstrap_peer)?;
    let attempt = bootstrap::Attempt::new(&nonce, &host, &bootstrap_peer);
    crate::diagnostic!(
        "{}",
        serde_json::json!({"event":"bootstrap_authenticated","role":"host","attempt":attempt})
    );
    deadline
        .step(
            bootstrap_ready.wait(deadline.remaining()?),
            &revoke,
            &bootstrap_peer,
            None,
        )
        .await?;
    // This timestamp is before the exact native connect that B authenticates.
    // B samples its parked origin only after that accept, establishing T_H <= T_B.
    let activate_by_tick_ms = bootstrap::tick_ms() + bootstrap::HOST_ACTIVATION_MS;
    let startup = deadline
        .step(
            transport::Client::connect_for(
                &nonce,
                transport::PipePurpose::Bootstrap,
                &bootstrap_peer,
            ),
            &revoke,
            &bootstrap_peer,
            None,
        )
        .await?;
    Ok(PreparedBroker {
        installed,
        host,
        bootstrap_peer,
        connection: startup,
        ready,
        revoke,
        nonce,
        guard,
        coordinated,
        activate_by_tick_ms,
        supervision,
    })
}

impl PreparedBroker {
    pub async fn wait_for_activation<T>(
        &self,
        future: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        bootstrap::Deadline::until_tick(self.activate_by_tick_ms)?
            .step(future, &self.revoke, &self.bootstrap_peer, None)
            .await
    }

    pub async fn activate(self, authorize: impl FnOnce() -> Result<()>) -> Result<ConnectedBroker> {
        let Self {
            installed,
            host,
            bootstrap_peer,
            connection: mut startup,
            ready,
            revoke,
            nonce,
            mut guard,
            coordinated,
            activate_by_tick_ms,
            supervision,
        } = self;
        ensure!(
            !supervision.is_cancelled(),
            "input activation was cancelled"
        );
        if coordinated {
            bootstrap::remaining_ticks(activate_by_tick_ms)?;
            guard.deadline = bootstrap::Deadline::new();
            installed.verify_process(&bootstrap_peer)?;
            peer::verify_linked_pair(&host, &bootstrap_peer)?;
        }
        let deadline = guard.deadline;
        let attempt = bootstrap::Attempt::new(&nonce, &host, &bootstrap_peer);
        deadline
            .step(
                async {
                    // Native revalidation and scheduling must not consume the
                    // send cutoff unnoticed. Check in the polled write body.
                    authorize()?;
                    write_start_owner(
                        &mut startup,
                        &bootstrap::HostFrame::StartOwner(attempt.clone()),
                        deadline,
                        coordinated.then_some(activate_by_tick_ms),
                        &supervision,
                    )
                    .await?;
                    Ok(())
                },
                &revoke,
                &bootstrap_peer,
                None,
            )
            .await?;
        let bootstrap::BootstrapFrame::OwnerCreated(chain) = deadline
            .step(
                transport::read_frame(&mut startup, Some(deadline.remaining()?)),
                &revoke,
                &bootstrap_peer,
                None,
            )
            .await?;
        ensure!(
            chain.attempt == attempt,
            "OwnerCreated differs from the authenticated bootstrap"
        );
        ensure!(
            chain.owner.pid != attempt.bootstrap.pid && chain.owner.pid != attempt.host.pid,
            "bootstrap did not nominate a distinct owner"
        );
        let owner = peer::Peer::open(&chain.owner)?;
        supervision.owner(owner.clone());
        installed.verify_process(&owner)?;
        peer::verify_high_child(&bootstrap_peer, &owner)?;
        let login = peer::verify_linked_pair(&host, &owner)?;
        owner.require_no_job()?;
        crate::diagnostic!(
            "{}",
            serde_json::json!({"event":"owner_created","role":"host","chain":chain,"owner_in_job":false})
        );
        ensure!(
            bootstrap_peer.is_alive()?,
            "bootstrap exited before adoption"
        );
        // B may validate this write and exit before the write future returns. Its
        // death is expected from here, but success still needs the original handle.
        deadline
            .step(
                async {
                    transport::write_frame(
                        &mut startup,
                        &bootstrap::HostFrame::OwnerAdopted(chain.clone()),
                        deadline.remaining()?.min(Duration::from_secs(5)),
                    )
                    .await?;
                    Ok(())
                },
                &revoke,
                &owner,
                None,
            )
            .await?;
        deadline
            .step(
                bootstrap_peer.clone().wait_for_exit(),
                &revoke,
                &owner,
                None,
            )
            .await?;
        let exit_code = bootstrap_peer.exit_code()?;
        ensure!(
            exit_code == 0,
            "bootstrap failed handoff with exit code {exit_code}"
        );
        deadline
            .step(
                transport::require_eof(&mut startup, deadline.remaining()?),
                &revoke,
                &owner,
                None,
            )
            .await?;
        owner.require_no_job()?;
        ensure!(
            peer::verify_linked_pair(&host, &owner)? == login,
            "owner login changed during handoff"
        );
        crate::diagnostic!(
            "{}",
            serde_json::json!({"event":"bootstrap_handoff_complete","role":"host","chain":chain,"bootstrap_exit_code":exit_code,"owner_in_job":false})
        );
        deadline
            .step(ready.wait(deadline.remaining()?), &revoke, &owner, None)
            .await?;
        let connection = deadline
            .step(
                transport::Client::connect(&nonce, &owner),
                &revoke,
                &owner,
                None,
            )
            .await?;
        Ok(ConnectedBroker {
            peer: owner,
            connection,
            revoke,
            nonce,
            login,
            startup: guard,
            supervision,
        })
    }
}

async fn write_start_owner(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    frame: &impl serde::Serialize,
    deadline: bootstrap::Deadline,
    activate_by_tick_ms: Option<u64>,
    supervision: &Supervision,
) -> Result<()> {
    let encoded = transport::encode_frame(frame)?;
    let timeout = deadline.remaining()?.min(Duration::from_secs(5));
    if let Some(cutoff) = activate_by_tick_ms {
        bootstrap::remaining_ticks(cutoff)?;
    }
    // Every fallible local preparation precedes the sticky boundary. From here
    // the first byte can create C, including when cancellation loses the reply.
    supervision.owner_requested();
    encoded.write(writer, timeout).await?;
    Ok(())
}
/// Shell APIs receive a normal drive path. Only a canonical local disk prefix
/// can be converted, and names whose meaning changes outside verbatim syntax
/// are rejected. Retained installation handles still prove the actual image.
pub(crate) fn shell_path(path: &Path) -> Result<PathBuf> {
    let mut parts = path.components();
    let drive = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => anyhow::bail!("Shell launch requires a local drive path"),
        },
        _ => anyhow::bail!("Shell launch requires a canonical absolute path"),
    };
    ensure!(
        parts.next() == Some(Component::RootDir),
        "Shell launch requires a rooted drive path"
    );
    let mut output = PathBuf::from(format!("{}:\\", char::from(drive)));
    for part in parts {
        let Component::Normal(name) = part else {
            anyhow::bail!("Shell launch path contains an ambiguous component")
        };
        let text = name.to_str().context("Shell path requires valid Unicode")?;
        ensure!(
            !text.ends_with([' ', '.'])
                && !text
                    .chars()
                    .any(|ch| ch < ' ' || "<>:\"/\\|?*".contains(ch)),
            "Shell launch path has a verbatim-only name"
        );
        let stem = text
            .split('.')
            .next()
            .unwrap_or(text)
            .trim_end_matches(' ')
            .to_uppercase();
        let reserved = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
        ensure!(!reserved, "Shell launch path contains a DOS device alias");
        output.push(name);
    }
    ensure!(
        output.file_name().is_some(),
        "Shell launch requires a filename"
    );
    Ok(output)
}

fn elevate(path: &std::path::Path, arguments: &[u16]) -> Result<Arc<OwnedHandle>> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: This worker successfully initialized its own COM apartment.
            unsafe {
                CoUninitialize();
            }
        }
    }
    // SAFETY: Dedicated worker thread; balance successful initialization locally.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
    }
    let _apartment = Apartment;
    let verb = peer::wide("runas")?;
    let executable = peer::wide(path)?;
    let directory = peer::wide(
        path.parent()
            .context("helper requires installation directory")?,
    )?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(executable.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        lpDirectory: PCWSTR(directory.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: All UTF-16 buffers remain valid through this synchronous launch;
    // the command is an installed executable, never a shell command string.
    unsafe {
        ShellExecuteExW(&mut info).context("local input-helper elevation was not completed")?;
    }
    ensure!(
        !info.hProcess.is_invalid(),
        "local elevation returned no process lifetime"
    );
    // SAFETY: SEE_MASK_NOCLOSEPROCESS transferred this exact owned process handle.
    Ok(Arc::new(unsafe {
        OwnedHandle::from_raw_handle(info.hProcess.0)
    }))
}

#[cfg(test)]
mod tests;
