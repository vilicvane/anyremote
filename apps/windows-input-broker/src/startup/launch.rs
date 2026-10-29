//! The bootstrap has no input controller and exactly one fixed creation site.
use super::*;
use std::{
    ffi::OsString,
    os::windows::io::{FromRawHandle, OwnedHandle},
};
use windows::{
    Win32::System::Threading::*,
    core::{PCWSTR, PWSTR},
};

pub(super) async fn serve(
    args: &Args,
    installed: &peer::InstalledBinary,
    host: Arc<peer::Peer>,
    bootstrap_peer: Arc<peer::Peer>,
    login: peer::LinkedLogin,
    mut deadline: bootstrap::Deadline,
    mut diagnostics: File,
) -> Result<()> {
    let ready = transport::Event::open(&args.nonce, transport::EventKind::BootstrapReady)?;
    let revoke = transport::Event::open(&args.nonce, transport::EventKind::Revoke)?;
    let mut child: Option<Arc<peer::Peer>> = None;
    let mut created_process: Option<Arc<OwnedHandle>> = None;
    let result = async {
        ensure!(!revoke.is_signaled()? && host.is_alive()?, "host revoked bootstrap startup");
        let attempt = bootstrap::Attempt::new(&args.nonce, &host, &bootstrap_peer);
        let server = transport::Server::create_for(&args.nonce, transport::PipePurpose::Bootstrap, &login)?;
        ready.signal()?;
        let mut connection = deadline.step(server.accept(&host, deadline.remaining()?), &revoke, &host, None).await?;
        // H samples its activation origin before initiating this exact pipe
        // connection. Native accept authenticates H before T_B is sampled, so
        // T_H <= T_B. H's 140s cutoff plus its 5s write stays below this 155s cap.
        let park_until = args.coordinated.then(|| bootstrap::tick_ms() + bootstrap::BOOTSTRAP_PARK_MS);
        if let Some(until) = park_until {
            deadline = bootstrap::Deadline::until_tick(until)?;
        }
        let start: bootstrap::HostFrame = deadline.step(transport::read_frame(&mut connection, Some(deadline.remaining()?)), &revoke, &host, None).await?;
        start.start(&attempt)?;
        if let Some(until) = park_until {
            bootstrap::remaining_ticks(until)?;
            deadline = bootstrap::Deadline::new();
            ensure!(peer::verify_linked_pair(&host, &bootstrap_peer)? == login, "bootstrap login changed while awaiting activation");
        }
        writeln!(diagnostics, "{}", serde_json::json!({"event":"bootstrap_authenticated","role":"bootstrap","attempt":attempt}))?;
        ensure!(!revoke.is_signaled()? && host.is_alive()?, "host revoked child creation");
        deadline.remaining()?;
        // No pipe field chooses the executable, token, environment or flags.
        let process = create_owner(installed, args)?;
        created_process = Some(process.clone());
        child = Some(peer::Peer::from_retained_handle(process)?);
        let owner = child.as_ref().expect("one child just created");
        ensure!(!revoke.is_signaled()? && host.is_alive()?, "host revoked during child creation");
        installed.verify_process(owner)?;
        peer::verify_high_child(&bootstrap_peer, owner)?;
        owner.require_no_job()?;
        let chain = attempt.with_owner(owner);
        writeln!(diagnostics, "{}", serde_json::json!({"event":"owner_created","role":"bootstrap","chain":chain,"owner_in_job":false}))?;
        deadline.step(async {
            transport::write_frame(&mut connection, &bootstrap::BootstrapFrame::OwnerCreated(chain.clone()), deadline.remaining()?.min(WRITE_DEADLINE)).await?;
            Ok(())
        }, &revoke, &host, Some(owner)).await?;
        let adoption: bootstrap::HostFrame = deadline.step(transport::read_frame(&mut connection, Some(deadline.remaining()?)), &revoke, &host, Some(owner)).await?;
        adoption.adopted(&chain)?;
        ensure!(!revoke.is_signaled()? && host.is_alive()? && owner.is_alive()?, "authority ended before adoption");
        writeln!(diagnostics, "{}", serde_json::json!({"event":"bootstrap_handoff_complete","role":"bootstrap","chain":chain}))?;
        Ok(())
    }.await;
    if result.is_err() {
        // Closing the startup connection exposes failure to H, whose guard
        // owns Revoke. B has only wait access and cannot modify that fence.
        // Retain the original process even if its identity query failed.
        if let Some(process) = &created_process {
            let observation = match deadline.remaining() {
                Ok(remaining) => peer::wait_handle(process.clone(), Some(remaining))
                    .await
                    .and_then(|exited| {
                        ensure!(
                            exited,
                            "owner exit remains unresolved at preparation deadline"
                        );
                        let mut code = 0;
                        // SAFETY: Original creation handle is retained and signaled.
                        unsafe {
                            GetExitCodeProcess(peer::raw(process), &mut code)?;
                        }
                        Ok(code)
                    }),
                Err(error) => Err(error),
            };
            let _ = writeln!(
                diagnostics,
                "{}",
                serde_json::json!({"event":"bootstrap_failed","role":"bootstrap","nonce":args.nonce,"owner":child.as_ref().map(|child|child.identity()),"owner_exit_code":observation.as_ref().ok(),"owner_exit_error":observation.err().map(|e|format!("{e:#}")),"error":result.as_ref().err().map(|e|format!("{e:#}"))})
            );
        }
    }
    result
}

fn create_owner(installed: &peer::InstalledBinary, args: &Args) -> Result<Arc<OwnedHandle>> {
    let executable = peer::wide(installed.path())?;
    let directory = peer::wide(
        installed
            .path()
            .parent()
            .context("owner requires installation directory")?,
    )?;
    let arguments = [
        installed.path().as_os_str().to_owned(),
        OsString::from("--role"),
        OsString::from("owner"),
        OsString::from("--nonce"),
        OsString::from(&args.nonce),
        OsString::from("--host-pid"),
        OsString::from(args.parent.pid.to_string()),
        OsString::from("--host-created"),
        OsString::from(args.parent.created_100ns.to_string()),
        OsString::from("--host-image"),
        args.parent.image.as_os_str().to_owned(),
    ];
    let mut command = bootstrap::command_line(&arguments)?;
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: Fixed protected application and directory; locally quoted writable
    // command buffer. No inherited handles, token substitution or suspended C.
    unsafe {
        CreateProcessW(
            PCWSTR(executable.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_BREAKAWAY_FROM_JOB,
            None,
            PCWSTR(directory.as_ptr()),
            &startup,
            &mut process,
        )?;
    }
    // SAFETY: CreateProcess transferred these two exact handles. Thread is unused.
    let _thread = unsafe { OwnedHandle::from_raw_handle(process.hThread.0) };
    // SAFETY: Retain the original CreateProcess process handle through adoption.
    Ok(Arc::new(unsafe {
        OwnedHandle::from_raw_handle(process.hProcess.0)
    }))
}
