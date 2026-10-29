//! Authenticate the local launch before creating the native input actor.
use crate::{
    actor, broker_bootstrap as bootstrap, broker_peer as peer, broker_protocol as wire,
    broker_transport as transport,
};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::Write, path::PathBuf, sync::Arc, time::Duration};

mod args;
mod launch;
mod owner;
use args::{Args, Role, arguments};

const WRITE_DEADLINE: Duration = Duration::from_secs(5);

pub(crate) fn run(log: &mut Option<File>) -> Result<()> {
    let deadline = bootstrap::Deadline::new();
    // SAFETY: Deliberate process-wide policy; the PE also scopes static imports.
    unsafe {
        use windows::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
        };
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)?;
    }
    let args = arguments(std::env::args_os().skip(1))?;
    let installed = peer::InstalledBinary::open(&std::env::current_exe()?)?;
    let role = match args.role {
        Role::Bootstrap => "bootstrap",
        Role::Owner => "broker",
    };
    // Both roles retain the protected installation. Never share a create-new log.
    let log_path = installed
        .path()
        .parent()
        .context("helper needs an installation directory")?
        .join(format!("{role}-{}.log", args.nonce));
    *log = Some(
        File::options()
            .write(true)
            .create_new(true)
            .open(log_path)?,
    );
    let helper = peer::Peer::current()?;
    installed.verify_process(&helper)?;
    let host = peer::Peer::open(&args.parent)?;
    let login = peer::verify_linked_pair(&host, &helper)?;
    writeln!(
        log.as_mut().expect("startup log opened"),
        "authenticated host={} helper={} session={}",
        login.host.pid,
        login.helper.pid,
        login.session_id
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let diagnostics = log.as_ref().expect("startup log opened").try_clone()?;
    let result = runtime.block_on(async {
        match &args.role {
            Role::Bootstrap => {
                launch::serve(
                    &args,
                    &installed,
                    host,
                    helper,
                    login,
                    deadline,
                    diagnostics,
                )
                .await
            }
            Role::Owner => {
                helper.require_no_job()?;
                owner::serve(args, host, helper, login, deadline, diagnostics).await
            }
        }
    });
    // The lease spans preparation, B adoption/failure, and C actor teardown.
    drop(installed);
    result
}

fn nonce_bytes(text: &str) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    for (index, value) in bytes.iter_mut().enumerate() {
        *value = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)?;
    }
    ensure!(bytes != [0; 32], "zero run nonce");
    Ok(bytes)
}
