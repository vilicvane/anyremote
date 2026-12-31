//! Actor ordering against a synthetic desktop observation and the real broker
//! supervisor/mailbox. Each fixture runs in its own process, without creating a
//! native input controller or injecting input. Empty-quarantine recovery retains
//! the production requirement that the thread belongs to WinSta0\Default. Desktop
//! interruptions are synthetic: this is not native UAC or lock acceptance.
use super::*;
use crate::{broker_protocol as wire, input_broker::tests::TestPeer};
use anyremote_session::{InputDesktopState as DesktopState, WindowsSessionReason};

fn isolated(name: &str) -> bool {
    native_test_desktop::isolated(&format!(
        "runtime::cleanup::tests::desktop_access_tests::{name}"
    ))
}

fn apartment_with_empty_quarantine() -> native::Apartment {
    let apartment = native::Apartment::new().unwrap();
    // This is a fresh exact-test child; no native InputController is constructed
    // anywhere in these fixtures. Recovery must confirm the empty local registry
    // before using it in the actual Runtime cleanup path. No UP can be emitted.
    InputController::recover_pending().expect("fresh child has no native input quarantine");
    apartment
}

fn drain(events: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| match event {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}

fn connect(runtime: &mut Runtime) -> (u64, mpsc::Receiver<Outbound>) {
    static NEXT_PEER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let peer_num = NEXT_PEER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (events, received) = mpsc::channel(64);
    let (result, mut response) = oneshot::channel();
    runtime.message(Message::Connect {
        peer: format!("desktop readiness fixture-{peer_num}"),
        events: events.into(),
        media: mpsc::channel(1).0,
        persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        audio: mpsc::channel(1).0,
        audio_datagram: None,
        microphone: tokio::sync::watch::channel(None).0,
        cancellation: Cancellation::new().unwrap(),
        telemetry: None,
        result,
    });
    (response.try_recv().unwrap().0, received)
}

fn complete_retirement(runtime: &mut Runtime, peer: &mut TestPeer, released_live_view: bool) {
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    let mut notice_seq = 3;
    if released_live_view {
        // ActiveAttachment::retire first releases held input; dropping its
        // BrokerInput then queues a separate priority binding revocation.
        let wire::HostFrame::Operation { op_id, command } = peer.commands.try_recv().unwrap()
        else {
            panic!("expected the live view's release operation")
        };
        assert!(matches!(
            command,
            wire::Mutation::Release {
                binding_id: 41,
                mode: wire::ReleaseMode::KeepBinding,
            }
        ));
        binding.phase = wire::BindingPhase::Releasing;
        binding.cleanup = Some(wire::Cleanup::Pending {
            error: wire::Failure::new(wire::FailureKind::CleanupPending, "fixture native release"),
        });
        peer.send(wire::HelperFrame {
            notice_seq,
            notice: wire::Notice::Completed {
                op_id,
                outcome: wire::Outcome::Accepted {
                    value: wire::Value::ReleaseStarted {},
                },
                status: wire::Status {
                    run: wire::RunPhase::Allowed,
                    binding: Some(binding.clone()),
                },
            },
        });
        notice_seq += 1;
    }
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Revoke {
            scope: wire::RevokeScope::Binding { binding_id: 41 },
            reason: wire::RevokeReason::ViewReplaced,
        }
    ));
    assert!(peer.commands.try_recv().is_err());
    binding.phase = wire::BindingPhase::Retiring;
    binding.cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(
            wire::FailureKind::CleanupPending,
            "fixture retirement pending",
        ),
    });
    peer.send(wire::HelperFrame {
        notice_seq,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    runtime.poll_broker();
    runtime.confirm_input_desktop();
    assert_eq!(runtime.desktop_ready_revision, None);
    assert!(matches!(
        runtime.poll_cleanup(false),
        CleanupResult::Pending { .. }
    ));
    notice_seq += 1;
    binding.phase = wire::BindingPhase::Retired;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });
    runtime.poll_broker();
    let cleanup = runtime.poll_cleanup(true);
    assert!(
        matches!(cleanup, CleanupResult::Complete),
        "cleanup={cleanup:?}; broker_failure={:?}; broker_status={:?}",
        runtime.input_broker.as_ref().unwrap().borrow().failure(),
        runtime.input_broker.as_ref().unwrap().borrow().status()
    );
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(
        runtime
            .input_broker
            .as_ref()
            .unwrap()
            .borrow()
            .switch_ready()
    );
}

fn ready(events: &[ServerEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::InputDesktopReady { revision } => Some(*revision),
            _ => None,
        })
        .collect()
}

#[test]
fn initial_connection_reports_busy_then_one_ready_only_after_actual_cleanup() {
    if isolated("initial_connection_reports_busy_then_one_ready_only_after_actual_cleanup") {
        return;
    }
    let _apartment = apartment_with_empty_quarantine();
    let (mut runtime, mut peer, mut existing, _) = broker_runtime(false, false);
    runtime.desktop_ready_revision = None;
    drain(&mut existing);
    let (connection, mut events) = connect(&mut runtime);
    let initial = drain(&mut events);
    assert!(matches!(initial.first(), Some(ServerEvent::Welcome { .. })));
    assert!(matches!(
        initial.get(1),
        Some(ServerEvent::InputDesktopChanged {
            state: DesktopState::DefaultActive,
            ..
        })
    ));
    assert!(ready(&initial).is_empty());
    runtime.confirm_input_desktop();
    assert!(ready(&drain(&mut events)).is_empty());
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(901).unwrap(),
            command: Command::Attach { window_id: 1 },
        },
    });
    assert!(drain(&mut events).iter().any(|event| matches!(event,
        ServerEvent::Error { request_id, error, .. }
        if request_id.get() == 901 && error.code == ErrorCode::SessionUnavailable
    )));
    complete_retirement(&mut runtime, &mut peer, false);
    runtime.confirm_input_desktop();
    let revision = runtime.input_desktop.current().revision;
    assert_eq!(ready(&drain(&mut events)), [revision]);
    drain(&mut existing);
    for _ in 0..3 {
        runtime.observe_input_desktop(true).unwrap();
        runtime.confirm_input_desktop();
    }
    assert!(
        drain(&mut events).is_empty(),
        "same revision must not duplicate Ready"
    );
    let (_, mut next) = connect(&mut runtime);
    let greeting = drain(&mut next);
    assert!(matches!(
        greeting.first(),
        Some(ServerEvent::Welcome { .. })
    ));
    assert!(
        matches!(greeting.get(1), Some(ServerEvent::InputDesktopChanged { revision: r, .. }) if *r == revision)
    );
    assert_eq!(ready(&greeting), [revision]);
    assert!(
        drain(&mut events).is_empty(),
        "a new client greeting is not a global Ready"
    );
}

#[test]
fn retired_precedes_ready_and_old_view_cannot_replay_after_default_returns() {
    if isolated("retired_precedes_ready_and_old_view_cannot_replay_after_default_returns") {
        return;
    }
    let _apartment = apartment_with_empty_quarantine();
    let _dpi = native::PhysicalPixels::new().unwrap();
    for interruption in [DesktopState::Unknown, DesktopState::DefaultActive] {
        let (mut runtime, mut peer, _initial_events, attachment) = broker_runtime(true, false);
        let connection = runtime.active.as_ref().unwrap().identity.connection_id;
        let old_revision = runtime.input_desktop.current().revision;
        // Regaining the desktop grant can republish the entire real catalog.
        // Give it the same independent budget as the network service. A single
        // 16-slot fixture channel can lose the replies this test must observe.
        let (events, mut control, mut input) = crate::network::outbox::channel();
        runtime.clients.get_mut(&connection).unwrap().events = events;
        let mut received_events = || {
            std::iter::from_fn(|| control.try_recv().ok())
                .chain(std::iter::from_fn(|| input.try_recv().ok()))
                .map(|delivery| delivery.event)
                .collect::<Vec<_>>()
        };
        // DefaultActive still creates a fresh hint/revision: this models a
        // coalesced A-B-A switch, not continuity of the old admitted desktop.
        runtime.input_desktop.test_set_state(interruption);
        runtime.observe_input_desktop(true).unwrap();
        runtime.confirm_input_desktop();
        let mut received = received_events();
        assert!(runtime.active.is_none());
        assert!(runtime.state.snapshot().attachments.is_empty());
        assert_eq!(runtime.state.snapshot().selected_attachment, None);
        assert_eq!(
            runtime.state.snapshot().lease,
            LeaseState::Releasing { attachment }
        );
        assert!(received.iter().any(|event| matches!(event,
            ServerEvent::AttachmentRetired { attachment: id, cleanup: CleanupResult::Pending { .. }, .. }
            if *id == attachment
        )));
        assert!(ready(&received).is_empty());
        if interruption != DesktopState::DefaultActive {
            runtime
                .input_desktop
                .test_set_state(DesktopState::DefaultActive);
            runtime.observe_input_desktop(true).unwrap();
        }
        runtime.confirm_input_desktop();
        received.extend(received_events());
        assert!(
            ready(&received).is_empty(),
            "Default observation alone is not cleanup proof"
        );
        complete_retirement(&mut runtime, &mut peer, true);
        runtime.confirm_input_desktop();
        received.extend(received_events());
        let revision = runtime.input_desktop.current().revision;
        assert!(revision > old_revision);
        assert_eq!(ready(&received), [revision]);
        let retired = received
            .iter()
            .position(|event| matches!(event, ServerEvent::AttachmentRetired { .. }))
            .unwrap();
        let available = received
            .iter()
            .position(|event| {
                matches!(
                    event,
                    ServerEvent::Lease {
                        lease: LeaseState::Available
                    }
                )
            })
            .unwrap();
        let ready_at = received
            .iter()
            .position(|event| matches!(event, ServerEvent::InputDesktopReady { .. }))
            .unwrap();
        assert!(retired < available && available < ready_at);

        runtime.message(Message::Input {
            connection,
            request: InputRequest {
                gesture: None,
                observe_root_drag: None,
                observe_root_resize: false,
                id: RequestId::new(902).unwrap(),
                attachment,
                command: InputCommand::Keyboard {
                    sequence: 1,
                    events: vec![anyremote_session::KeyboardEvent::KeyboardReset { epoch: 1 }],
                },
            },
        });
        runtime.message(Message::Control {
            connection,
            request: ControlRequest {
                id: RequestId::new(903).unwrap(),
                command: Command::SelectView { attachment },
            },
        });
        let replay = received_events();
        assert!(runtime.failed_clients.is_empty(), "fixture delivery failed");
        assert!(replay.iter().any(|event| matches!(event,
            ServerEvent::InputResult { request_id, outcome: InputOutcome::Rejected { .. }, state: None, .. }
            if request_id.get() == 902
        )));
        assert!(replay.iter().any(|event| matches!(event,
            ServerEvent::Error { request_id, .. } if request_id.get() == 903
        )));
        assert!(!replay.iter().any(|event| matches!(
            event,
            ServerEvent::ViewSelected { .. } | ServerEvent::Attached { .. }
        )));
        assert!(
            peer.commands.try_recv().is_err(),
            "no stale reset reaches the helper"
        );
        assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
        runtime.confirm_input_desktop();
        assert!(ready(&received_events()).is_empty());
    }
}

#[test]
fn authority_revocation_cannot_publish_ready_from_a_readable_default_desktop() {
    if isolated("authority_revocation_cannot_publish_ready_from_a_readable_default_desktop") {
        return;
    }
    let _apartment = apartment_with_empty_quarantine();
    let (mut runtime, mut peer, mut events, _) = broker_runtime(false, false);
    runtime.desktop_ready_revision = None;
    drain(&mut events);
    runtime
        .authority
        .revoke(WindowsSessionReason::ExplicitReturn)
        .unwrap();
    runtime
        .input_desktop
        .test_set_state(DesktopState::DefaultActive);
    runtime.observe_input_desktop(true).unwrap();
    complete_retirement(&mut runtime, &mut peer, false);
    runtime.confirm_input_desktop();
    let observed = drain(&mut events);
    assert!(observed.iter().any(|event| matches!(
        event,
        ServerEvent::InputDesktopChanged {
            state: DesktopState::AuthorityUnavailable,
            ..
        }
    )));
    assert!(ready(&observed).is_empty());
    assert_eq!(runtime.desktop_ready_revision, None);
    assert!(!runtime.authority.allowed());
}
