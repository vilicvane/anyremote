use super::*;

pub(super) async fn serve(
    args: Args,
    host: Arc<peer::Peer>,
    helper: Arc<peer::Peer>,
    login: peer::LinkedLogin,
    deadline: bootstrap::Deadline,
    mut diagnostics: File,
) -> Result<()> {
    let ready = transport::Event::open(&args.nonce, transport::EventKind::Ready)?;
    let revoke = transport::Event::open(&args.nonce, transport::EventKind::Revoke)?;
    ensure!(
        !revoke.is_signaled()? && host.is_alive()?,
        "host revoked startup"
    );
    let server = transport::Server::create(&args.nonce, &login)?;
    let (security, security_error) = match server.security_descriptor() {
        Ok(security) => (Some(security), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    writeln!(
        diagnostics,
        "{}",
        serde_json::json!({
            "event": "pipe_created", "nonce": args.nonce,
            "role": "owner", "owner": helper.identity(), "owner_in_job": false,
            "security_descriptor": security, "security_descriptor_error": security_error,
        })
    )?;
    ready.signal()?;
    let connection = deadline
        .step(
            server.accept(&host, deadline.remaining()?),
            &revoke,
            &host,
            None,
        )
        .await?;
    let (mut reader, mut writer) = connection.into_split();
    let first: wire::HostFrame = deadline
        .step(
            transport::read_frame(&mut reader, Some(deadline.remaining()?)),
            &revoke,
            &host,
            None,
        )
        .await?;
    first.validate()?;
    let wire::HostFrame::Hello(hello) = first else {
        anyhow::bail!("first broker frame must be Hello")
    };
    let nonce = nonce_bytes(&args.nonce)?;
    ensure!(
        hello.run_nonce == nonce
            && hello.host == login.host
            && hello.expected_helper == login.helper
            && hello.login == login.medium.login,
        "Hello does not match authenticated native peers"
    );
    deadline.remaining()?;
    helper.require_no_job()?;
    ensure!(
        peer::verify_linked_pair(&host, &helper)? == login,
        "owner login changed before actor admission"
    );
    ensure!(
        !revoke.is_signaled()? && host.is_alive()?,
        "host revoked handshake"
    );
    let ack = wire::HelloAck {
        version: wire::VERSION,
        run_nonce: nonce,
        host: login.host.clone(),
        helper: login.helper.clone(),
        host_token: login.medium,
        helper_token: login.high,
        linked_medium_authentication_id: login.medium_authentication_id,
    };
    let actor::ActorHandle {
        sender,
        mut notices,
        thread,
    } = actor::spawn(actor::ActorConfig {
        hello,
        hello_ack: ack,
        host,
        revoke,
    })?;
    let incoming = sender.clone();
    let mut read_task = tokio::spawn(async move {
        loop {
            let frame: wire::HostFrame = transport::read_frame(&mut reader, None).await?;
            frame.validate()?;
            incoming.send(frame)?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    });
    let mut write_task = tokio::spawn(async move {
        let mut completed_operations = 0_u64;
        let mut established_bindings = 0_u64;
        while let Some(frame) = notices.recv().await {
            let stopped = matches!(frame.notice, wire::Notice::Stopped { .. });
            transport::write_frame(&mut writer, &frame, WRITE_DEADLINE).await?;
            // These are diagnostics of notices actually written, never an
            // alternate cleanup authority. Do not retain input event contents.
            match &frame.notice {
                wire::Notice::HelloAck(ack) => writeln!(
                    diagnostics,
                    "{}",
                    serde_json::json!({
                        "event": "hello_ack_written", "notice_seq": frame.notice_seq,
                        "ack": ack,
                    })
                )?,
                wire::Notice::Completed { outcome, .. } => {
                    completed_operations += 1;
                    if matches!(
                        outcome,
                        wire::Outcome::Accepted {
                            value: wire::Value::Bound { .. }
                        }
                    ) {
                        established_bindings += 1;
                    }
                }
                wire::Notice::Stopped { status } => writeln!(
                    diagnostics,
                    "{}",
                    serde_json::json!({
                        "event": "stopped_notice_written", "notice_seq": frame.notice_seq,
                        "run": status.run,
                        "binding_id": status.binding.as_ref().map(|b| b.binding_id),
                        "binding_phase": status.binding.as_ref().map(|b| b.phase),
                        "cleanup_complete": status.binding.as_ref().is_none_or(|b|
                            b.cleanup == Some(wire::Cleanup::Complete {})),
                        "completed_operations": completed_operations,
                        "established_bindings": established_bindings,
                    })
                )?,
                wire::Notice::Changed { .. } => {}
            }
            if stopped {
                return Ok::<bool, anyhow::Error>(true);
            }
        }
        Ok(false)
    });
    enum First {
        Read(Result<()>),
        Write(Result<bool>),
    }
    let first = tokio::select! {
        result = &mut read_task => First::Read(result.context("broker reader task failed").and_then(|result| result)),
        result = &mut write_task => First::Write(result.context("broker writer task failed").and_then(|result| result)),
    };
    // Transport failure cannot discard native ownership. Revocation wakes the
    // separate actor, and its thread lives until the original cleanup succeeds.
    sender.revoke();
    read_task.abort();
    drop(sender);
    let native = tokio::task::spawn_blocking(move || {
        thread
            .join()
            .map_err(|_| anyhow::anyhow!("broker actor panicked"))?
    })
    .await
    .context("broker teardown waiter failed")?;
    let written = match first {
        First::Write(result) => result,
        First::Read(read_result) => {
            if let Err(error) = read_result {
                eprintln!("broker input connection ended: {error:#}");
            }
            write_task.await.context("broker writer task failed")?
        }
    };
    native?;
    ensure!(
        written?,
        "broker output ended without a completed shutdown receipt"
    );
    Ok(())
}
