use super::*;

fn ack() -> wire::HelloAck {
    let medium = wire::TokenFacts {
        login: wire::LoginFacts {
            session_id: 1,
            user_sid: "S-1-5-21-test".into(),
            authentication_id: 11,
            logon_time_100ns: 12,
        },
        logon_sid: "S-1-5-5-1-2".into(),
        integrity_rid: 0x2000,
        elevated: false,
        elevation_type: 3,
        ui_access: false,
    };
    let mut high = medium.clone();
    high.login.authentication_id = 13;
    high.integrity_rid = 0x3000;
    high.elevated = true;
    high.elevation_type = 2;
    wire::HelloAck {
        version: wire::VERSION,
        run_nonce: [1; 32],
        host: wire::ProcessKey {
            pid: 1,
            created_100ns: 10,
        },
        helper: wire::ProcessKey {
            pid: 2,
            created_100ns: 20,
        },
        host_token: medium,
        helper_token: high,
        linked_medium_authentication_id: 11,
    }
}

fn starting() -> (InputBroker, super::super::tests::TestPeer) {
    let (mut broker, peer) = super::super::tests::supervisor();
    broker.progress.notice_seq = 0;
    broker.progress.next_operation = 1;
    broker.progress.pending = None;
    broker.progress.binding = None;
    broker.expected_ack = Some(ack());
    (broker, peer)
}

#[test]
fn failed_initialization_keeps_the_only_owner_until_explicit_runtime_transfer() {
    let (broker, mut peer) = starting();
    let slot = BrokerSlot::default();
    *slot.value.lock().unwrap() = Some(broker);
    assert!(!slot.transferred());
    assert_eq!(slot.generation(), Some(1));
    assert!(matches!(
        slot.cleanup(),
        Some(CleanupResult::Pending { .. })
    ));
    assert_eq!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Shutdown {}
    );
    assert!(matches!(
        slot.cleanup(),
        Some(CleanupResult::Pending { .. })
    ));
    assert!(
        peer.commands.try_recv().is_err(),
        "cleanup observation must not resend shutdown"
    );
    let retained = slot.take().unwrap();
    assert!(slot.transferred());
    assert!(slot.take().is_none());
    assert!(retained.progress.stopping);
}

#[test]
fn medium_runtime_transfer_also_disables_prehello_startup_proof() {
    let slot = BrokerSlot::default();
    assert!(slot.take().is_none());
    assert!(slot.transferred());
}

#[test]
fn canceled_handshake_can_drain_ack_and_stopped_without_discarding_the_reader() {
    let (mut broker, peer) = starting();
    broker.shutdown();
    peer.send(wire::HelperFrame {
        notice_seq: 1,
        notice: wire::Notice::HelloAck(ack()),
    });
    peer.send(wire::HelperFrame {
        notice_seq: 2,
        notice: wire::Notice::Stopped {
            status: wire::Status {
                run: wire::RunPhase::Stopping,
                binding: None,
            },
        },
    });
    broker.poll();
    assert!(broker.expected_ack.is_none());
    assert!(broker.progress.stopped);
    assert!(broker.failure().is_none());
    assert!(
        matches!(broker.shutdown_cleanup(), CleanupResult::Pending { .. }),
        "Stopped does not substitute for the exact retained process exit"
    );
}

#[test]
fn wrong_ack_cannot_become_terminal_proof_after_later_stopped() {
    let (mut broker, peer) = starting();
    let mut wrong = ack();
    wrong.helper.created_100ns += 1;
    peer.send(wire::HelperFrame {
        notice_seq: 1,
        notice: wire::Notice::HelloAck(wrong),
    });
    broker.poll();
    assert!(broker.failure().is_some());
    peer.send(wire::HelperFrame {
        notice_seq: 2,
        notice: wire::Notice::Stopped {
            status: wire::Status {
                run: wire::RunPhase::Stopping,
                binding: None,
            },
        },
    });
    broker.poll();
    assert!(!broker.progress.stopped);
    assert!(matches!(
        broker.shutdown_cleanup(),
        CleanupResult::Pending { .. }
    ));
}
