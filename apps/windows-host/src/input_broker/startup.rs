//! A one-time runtime transfer; failed initialization leaves the supervisor here.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Default)]
pub(crate) struct BrokerSlot {
    value: Arc<Mutex<Option<InputBroker>>>,
    transferred: Arc<AtomicBool>,
}

#[cfg(test)]
#[path = "startup_tests.rs"]
mod tests;

impl BrokerSlot {
    pub fn take(&self) -> Option<InputBroker> {
        let value = self.value.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Even a Medium-only runtime now owns local input/text cleanup proof.
        self.transferred.store(true, Ordering::Release);
        value
    }

    pub fn transferred(&self) -> bool {
        self.transferred.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> Option<u64> {
        self.value
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(InputBroker::generation)
    }

    pub fn cleanup(&self) -> Option<CleanupResult> {
        let mut value = self.value.lock().unwrap_or_else(|e| e.into_inner());
        value.as_mut().map(|broker| {
            broker.shutdown();
            broker.poll();
            broker.shutdown_cleanup()
        })
    }

    pub async fn changed(&self) {
        let mailbox = self
            .value
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|b| b.mailbox.clone());
        match mailbox {
            Some(mailbox) => mailbox.notify.notified().await,
            None => std::future::pending().await,
        }
    }
}

impl InputBroker {
    /// The slot owns the reader, peer and startup fence before Hello can be sent.
    /// A cancelled/failed handshake leaves them available for terminal drainage.
    pub async fn start_into(
        connected: ConnectedBroker,
        generation: u64,
        slot: &BrokerSlot,
    ) -> Result<()> {
        let nonce = parse_nonce(&connected.nonce)?;
        let hello = wire::HostFrame::Hello(wire::HostHello {
            version: wire::VERSION,
            run_nonce: nonce,
            host: connected.login.host.clone(),
            expected_helper: connected.login.helper.clone(),
            authority_generation: generation,
            login: connected.login.medium.login.clone(),
        });
        hello.validate()?;
        // Fallible native mailbox allocation occurs before the first possible Hello byte.
        let mailbox = Arc::new(Mailbox::new()?);
        let expected_ack = wire::HelloAck {
            version: wire::VERSION,
            run_nonce: nonce,
            host: connected.login.host.clone(),
            helper: connected.login.helper.clone(),
            host_token: connected.login.medium.clone(),
            helper_token: connected.login.high.clone(),
            linked_medium_authentication_id: connected.login.medium_authentication_id,
        };
        let handshake_deadline =
            tokio::time::Instant::now() + connected.startup.deadline.remaining()?.min(TIMEOUT);
        let supervision = connected.supervision.clone();
        let revoke = Arc::new(connected.revoke);
        let (mut reader, mut output) = tokio::io::split(connected.connection);
        let (writer, mut commands) = mpsc::channel::<wire::HostFrame>(4);
        let read_mailbox = mailbox.clone();
        let read_revoke = revoke.clone();
        let read = tokio::spawn(async move {
            loop {
                // Handshake timeout does not cancel a partially read frame.
                let result = broker_transport::read_frame(&mut reader, None).await;
                let failed = result.is_err();
                read_mailbox.put(result);
                if failed {
                    let _ = read_revoke.signal();
                    break;
                }
            }
        });
        let write_mailbox = mailbox.clone();
        let write_revoke = revoke.clone();
        let write = tokio::spawn(async move {
            while let Some(frame) = commands.recv().await {
                if let Err(error) =
                    broker_transport::write_frame(&mut output, &frame, TIMEOUT).await
                {
                    let _ = write_revoke.signal();
                    write_mailbox.put(Err(error.into()));
                    break;
                }
            }
        });
        let exit_peer = connected.peer.clone();
        let exit_mailbox = mailbox.clone();
        let exited = tokio::spawn(async move {
            exit_mailbox.peer_exited(exit_peer.wait_for_exit().await);
        });
        let broker = Self {
            _peer: connected.peer,
            revoke,
            writer: writer.clone(),
            tasks: vec![read, write, exited],
            mailbox: mailbox.clone(),
            progress: Progress {
                notice_seq: 0,
                next_operation: 1,
                pending: None,
                binding: None,
                failure: None,
                stopping: false,
                stopped: false,
                generation,
                observed_run: wire::RunPhase::Allowed,
            },
            exit_reported: false,
            startup: Some(connected.startup),
            expected_ack: Some(expected_ack),
        };
        {
            let mut value = slot.value.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                value.is_none() && !slot.transferred(),
                "broker startup slot already used"
            );
            *value = Some(broker);
        }
        ensure!(
            !supervision.is_cancelled(),
            "broker startup cancelled before Hello"
        );
        supervision.hello_may_have_admitted();
        writer
            .send(hello)
            .await
            .context("broker Hello writer ended")?;
        loop {
            let changed = mailbox.notify.notified();
            {
                let mut value = slot.value.lock().unwrap_or_else(|e| e.into_inner());
                let broker = value.as_mut().context("broker moved before handshake")?;
                broker.poll();
                ensure!(
                    broker.progress.failure.is_none(),
                    "broker handshake failed: {:?}",
                    broker.progress.failure
                );
                ensure!(!broker.progress.stopping, "broker revoked during handshake");
                if broker.expected_ack.is_none() {
                    return Ok(());
                }
            }
            tokio::select! {
                biased;
                _ = supervision.cancelled() => bail!("broker Hello cancelled"),
                result = tokio::time::timeout_at(handshake_deadline, changed) => {
                    result.context("broker Hello acknowledgment timed out")?;
                }
            }
        }
    }

    pub(super) fn acknowledge(&mut self, frame: wire::HelperFrame) -> Result<()> {
        frame.validate()?;
        let expected = self
            .expected_ack
            .as_ref()
            .context("unexpected startup acknowledgment")?;
        let wire::Notice::HelloAck(ack) = &frame.notice else {
            bail!("broker did not acknowledge startup");
        };
        ensure!(
            frame.notice_seq == 1 && ack == expected,
            "broker handshake differs from authenticated native peers"
        );
        self.progress.notice_seq = 1;
        crate::diagnostic!(
            "{}",
            serde_json::json!({
                "event":"input_broker_authenticated", "notice_seq":1,
                "version":ack.version,"authority_generation":self.progress.generation,
                "run_nonce":ack.run_nonce.iter().map(|b|format!("{b:02x}")).collect::<String>(),
                "host":ack.host,"helper":ack.helper,"host_token":ack.host_token,
                "helper_token":ack.helper_token,"linked_medium_authentication_id":ack.linked_medium_authentication_id,
            })
        );
        self.expected_ack = None;
        if let Some(mut startup) = self.startup.take() {
            startup.disarm();
        }
        Ok(())
    }
}
