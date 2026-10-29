use super::*;

/// A real host supervisor/mailbox with an inert in-process peer. It cannot
/// connect, elevate or inject input; tests supply strictly validated notices.
pub(crate) struct TestPeer {
    mailbox: Arc<Mailbox>,
    pub(crate) commands: mpsc::Receiver<wire::HostFrame>,
}

impl TestPeer {
    pub(crate) fn send(&self, frame: wire::HelperFrame) {
        self.mailbox.put(Ok(frame));
    }

    pub(crate) fn exited(&self) {
        self.mailbox.peer_exited(Ok(()));
    }

    fn eof(&self) {
        self.mailbox.put(Err(anyhow::anyhow!("reader EOF")));
    }
}

pub(crate) fn supervisor() -> (InputBroker, TestPeer) {
    let peer = crate::broker_peer::Peer::current().unwrap();
    supervisor_for_peer(peer)
}

pub(crate) fn supervisor_for_peer(peer: Arc<crate::broker_peer::Peer>) -> (InputBroker, TestPeer) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nonce = format!(
        "{:032x}{:032x}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let revoke = broker_transport::Event::create(
        &nonce,
        broker_transport::EventKind::Revoke,
        &peer.token().logon_sid,
    )
    .unwrap();
    let mailbox = Arc::new(Mailbox::new().unwrap());
    let (writer, commands) = mpsc::channel(4);
    (
        InputBroker {
            _peer: peer,
            revoke: Arc::new(revoke),
            writer,
            tasks: Vec::new(),
            mailbox: mailbox.clone(),
            progress: bound(),
            exit_reported: false,
            startup: None,
            expected_ack: None,
        },
        TestPeer { mailbox, commands },
    )
}

fn request() -> wire::BindRequest {
    wire::BindRequest {
        attempt: wire::BindAttempt {
            authority_generation: 1,
            attempt_id: 1,
        },
        parent_display: wire::ParentDisplayStamp {
            display_id: 17,
            topology_revision: 2,
        },
        monitor: wire::MonitorFacts {
            device_name: "test-display".into(),
            bounds: [0, 0, 800, 600],
            virtual_bounds: [0, 0, 800, 600],
            dpi: [96, 96],
            primary: true,
        },
    }
}

fn status(phase: wire::BindingPhase) -> wire::Status {
    let request = request();
    wire::Status {
        run: wire::RunPhase::Allowed,
        binding: Some(wire::BindingStatus {
            binding_id: 41,
            attempt: request.attempt,
            parent_display: request.parent_display,
            monitor: request.monitor,
            phase,
            input: wire::InputState::default(),
            cleanup: (phase == wire::BindingPhase::Retired).then_some(wire::Cleanup::Complete {}),
        }),
    }
}

fn pending_operation(id: u64, command: wire::Mutation, reported: bool) -> Pending {
    Pending {
        id,
        command,
        deadline: Instant::now() + TIMEOUT,
        reported,
    }
}

fn bound() -> Progress {
    let mut state = Progress {
        notice_seq: 1,
        next_operation: 2,
        generation: 1,
        pending: Some(pending_operation(1, wire::Mutation::Bind(request()), false)),
        binding: None,
        failure: None,
        stopping: false,
        stopped: false,
        observed_run: wire::RunPhase::Allowed,
    };
    let mut events = Vec::new();
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 2,
                notice: wire::Notice::Completed {
                    op_id: 1,
                    outcome: wire::Outcome::Accepted {
                        value: wire::Value::Bound { binding_id: 41 },
                    },
                    status: status(wire::BindingPhase::Bound),
                },
            },
            &mut events,
        )
        .unwrap();
    assert!(matches!(events[0], BrokerEvent::Completed { op_id: 1, .. }));
    state
}

fn reset() -> wire::Mutation {
    wire::Mutation::Input {
        binding_id: 41,
        input: wire::InputOp::Keyboard {
            sequence: 12,
            events: vec![wire::KeyboardEvent::Reset { epoch: 7 }],
        },
    }
}

fn completed(sequence: Option<u64>, notice_seq: u64) -> wire::HelperFrame {
    let mut actual = status(wire::BindingPhase::Bound);
    let input = &mut actual.binding.as_mut().unwrap().input;
    input.epoch = 7;
    input.synchronized = true;
    wire::HelperFrame {
        notice_seq,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Accepted {
                value: wire::Value::Applied {
                    keyboard_sequence: sequence,
                },
            },
            status: actual,
        },
    }
}

#[test]
fn native_cleanup_completed_in_the_same_drain_is_adopted_without_another_release() {
    let (mut broker, mut peer) = supervisor();
    let wire::Mutation::Input { binding_id, input } = reset() else {
        unreachable!()
    };
    broker.input(binding_id, input).unwrap();
    peer.commands.try_recv().unwrap();
    let mut actual = status(wire::BindingPhase::Releasing);
    actual.binding.as_mut().unwrap().cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(wire::FailureKind::CleanupPending, "capture remains held"),
    });
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Rejected {
                error: wire::Failure::new(wire::FailureKind::Native, "native input failed"),
            },
            status: actual.clone(),
        },
    });
    let binding = actual.binding.as_mut().unwrap();
    binding.phase = wire::BindingPhase::Bound;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 4,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: actual,
        },
    });
    broker.poll();
    broker.release(binding_id, false).unwrap();
    assert!(matches!(
        broker.cleanup(binding_id),
        CleanupResult::Complete
    ));
    assert!(peer.commands.try_recv().is_err());
}

#[test]
fn empty_native_binding_still_blocks_cross_process_controller_switch() {
    let mut state = bound();
    assert!(
        state
            .binding
            .as_ref()
            .unwrap()
            .status
            .input
            .pressed
            .is_empty()
    );
    assert!(
        !state.switch_ready(),
        "an empty ledger is not controller retirement"
    );
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 3,
                notice: wire::Notice::Changed {
                    reason: wire::ChangeReason::CleanupProgress,
                    status: status(wire::BindingPhase::Retired),
                },
            },
            &mut Vec::new(),
        )
        .unwrap();
    assert!(state.switch_ready());
}

#[test]
fn lost_outcome_late_reply_updates_cleanup_without_second_terminal_reply() {
    let mut state = bound();
    state.pending = Some(pending_operation(2, reset(), true));
    state.failure = Some("delivery uncertain".into());
    state.binding.as_mut().unwrap().retire_requested = true;
    let mut events = Vec::new();
    state
        .apply_frame(completed(Some(12), 3), &mut events)
        .unwrap();
    assert!(events.iter().all(|event| !matches!(
        event,
        BrokerEvent::Completed { .. } | BrokerEvent::Unknown { .. }
    )));
    assert!(state.pending.is_none());
    assert!(!state.switch_ready());
    assert!(state.binding.as_ref().unwrap().status.input.synchronized);
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 4,
                notice: wire::Notice::Changed {
                    reason: wire::ChangeReason::CleanupProgress,
                    status: status(wire::BindingPhase::Retired),
                },
            },
            &mut events,
        )
        .unwrap();
    assert!(state.switch_ready());
    assert_eq!(state.failure.as_deref(), Some("delivery uncertain"));
}

#[test]
fn stopped_can_prove_cleanup_without_inventing_an_undecoded_operation_outcome() {
    let mut state = bound();
    state.pending = Some(pending_operation(2, reset(), false));
    let mut final_status = status(wire::BindingPhase::Retired);
    final_status.run = wire::RunPhase::Stopping;
    let mut events = Vec::new();
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 3,
                notice: wire::Notice::Stopped {
                    status: final_status.clone(),
                },
            },
            &mut events,
        )
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, BrokerEvent::Unknown { op_id: 2, .. }))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, BrokerEvent::Completed { .. }))
    );
    assert!(state.stopped && state.switch_ready());
    assert!(
        state
            .apply_frame(
                wire::HelperFrame {
                    notice_seq: 4,
                    notice: wire::Notice::Stopped {
                        status: final_status
                    },
                },
                &mut events
            )
            .is_err()
    );
}

#[test]
fn input_acknowledgment_must_match_original_sequence_and_operation() {
    for sequence in [None, Some(13)] {
        let mut state = bound();
        state.pending = Some(pending_operation(2, reset(), false));
        assert!(
            state
                .apply_frame(completed(sequence, 3), &mut Vec::new())
                .is_err()
        );
        assert!(state.pending.is_some());
        assert_eq!(state.binding.as_ref().unwrap().status.input.epoch, 0);
    }
    let mut state = bound();
    state.pending = Some(pending_operation(9, reset(), false));
    assert!(
        state
            .apply_frame(completed(Some(12), 3), &mut Vec::new())
            .is_err()
    );
    assert_eq!(state.pending.as_ref().unwrap().id, 9);
}

#[test]
fn duplicate_result_cannot_acknowledge_or_publish_a_second_operation() {
    let mut state = bound();
    state.pending = Some(pending_operation(2, reset(), false));
    let mut events = Vec::new();
    state
        .apply_frame(completed(Some(12), 3), &mut events)
        .unwrap();
    assert!(
        state
            .apply_frame(completed(Some(12), 4), &mut events)
            .is_err()
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, BrokerEvent::Completed { op_id: 2, .. }))
            .count(),
        1
    );
}

#[test]
fn later_status_cannot_rebind_display_facts_or_resurrect_retired_identity() {
    let mut state = bound();
    let mut changed = status(wire::BindingPhase::Bound);
    changed.binding.as_mut().unwrap().monitor.bounds[2] = 799;
    assert!(
        state
            .apply_frame(
                wire::HelperFrame {
                    notice_seq: 3,
                    notice: wire::Notice::Changed {
                        reason: wire::ChangeReason::CleanupProgress,
                        status: changed,
                    }
                },
                &mut Vec::new()
            )
            .is_err()
    );
    assert_eq!(
        state.binding.as_ref().unwrap().status.monitor.bounds[2],
        800
    );

    let mut state = bound();
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 3,
                notice: wire::Notice::Changed {
                    reason: wire::ChangeReason::CleanupProgress,
                    status: status(wire::BindingPhase::Retired),
                },
            },
            &mut Vec::new(),
        )
        .unwrap();
    assert!(
        state
            .apply_frame(
                wire::HelperFrame {
                    notice_seq: 4,
                    notice: wire::Notice::Changed {
                        reason: wire::ChangeReason::CleanupProgress,
                        status: status(wire::BindingPhase::Bound),
                    }
                },
                &mut Vec::new()
            )
            .is_err()
    );
    assert!(state.switch_ready());
}

#[test]
fn bind_native_facts_must_match_exact_original_attempt() {
    let mut state = bound();
    state.binding = None;
    state.pending = Some(pending_operation(2, wire::Mutation::Bind(request()), false));
    let mut mismatched = status(wire::BindingPhase::Bound);
    mismatched
        .binding
        .as_mut()
        .unwrap()
        .parent_display
        .topology_revision += 1;
    assert!(
        state
            .apply_frame(
                wire::HelperFrame {
                    notice_seq: 3,
                    notice: wire::Notice::Completed {
                        op_id: 2,
                        outcome: wire::Outcome::Accepted {
                            value: wire::Value::Bound { binding_id: 41 }
                        },
                        status: mismatched,
                    }
                },
                &mut Vec::new()
            )
            .is_err()
    );
    assert!(state.binding.is_none());
}

#[test]
fn observed_run_revocation_cannot_be_reversed_by_a_later_notice() {
    let mut state = bound();
    let mut revoked = status(wire::BindingPhase::Retiring);
    revoked.run = wire::RunPhase::Revoked;
    revoked.binding.as_mut().unwrap().cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(wire::FailureKind::CleanupPending, "cleanup pending"),
    });
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 3,
                notice: wire::Notice::Changed {
                    reason: wire::ChangeReason::RunRevoked,
                    status: revoked,
                },
            },
            &mut Vec::new(),
        )
        .unwrap();
    assert!(
        state
            .apply_frame(
                wire::HelperFrame {
                    notice_seq: 4,
                    notice: wire::Notice::Changed {
                        reason: wire::ChangeReason::CleanupProgress,
                        status: status(wire::BindingPhase::Bound),
                    }
                },
                &mut Vec::new()
            )
            .is_err()
    );
    assert!(state.stopping);
    assert_eq!(
        state.binding.as_ref().unwrap().status.phase,
        wire::BindingPhase::Retiring
    );
}

#[test]
fn local_shutdown_does_not_discard_an_earlier_actual_operation_result() {
    let mut state = bound();
    state.pending = Some(pending_operation(2, reset(), false));
    state.stopping = true;
    state.binding.as_mut().unwrap().retire_requested = true;
    let mut events = Vec::new();
    state
        .apply_frame(completed(Some(12), 3), &mut events)
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, BrokerEvent::Completed { op_id: 2, .. }))
            .count(),
        1
    );
    assert!(state.stopping && !state.switch_ready());
}

#[test]
fn normal_shutdown_requires_terminal_proof_and_exact_process_exit() {
    for (stopped, exited) in [(false, false), (false, true), (true, false)] {
        assert!(matches!(
            terminal_cleanup(stopped, Ok(exited)),
            CleanupResult::Pending { .. }
        ));
    }
    assert!(matches!(
        terminal_cleanup(true, Ok(true)),
        CleanupResult::Complete
    ));
    assert!(matches!(
        terminal_cleanup(true, Err(anyhow::anyhow!("query failed"))),
        CleanupResult::Pending { .. }
    ));
}

#[test]
fn retired_binding_is_not_the_normal_shutdown_barrier() {
    let mut state = bound();
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 3,
                notice: wire::Notice::Changed {
                    reason: wire::ChangeReason::CleanupProgress,
                    status: status(wire::BindingPhase::Retired),
                },
            },
            &mut Vec::new(),
        )
        .unwrap();
    assert!(state.switch_ready());
    assert!(matches!(
        terminal_cleanup(state.stopped, Ok(true)),
        CleanupResult::Pending { .. }
    ));
    let mut stopped = status(wire::BindingPhase::Retired);
    stopped.run = wire::RunPhase::Stopping;
    state
        .apply_frame(
            wire::HelperFrame {
                notice_seq: 4,
                notice: wire::Notice::Stopped { status: stopped },
            },
            &mut Vec::new(),
        )
        .unwrap();
    assert!(matches!(
        terminal_cleanup(state.stopped, Ok(false)),
        CleanupResult::Pending { .. }
    ));
    assert!(matches!(
        terminal_cleanup(state.stopped, Ok(true)),
        CleanupResult::Complete
    ));
}

#[test]
fn process_exit_wake_preserves_unread_result_and_terminal_frames() {
    let (mut broker, peer) = supervisor();
    broker
        .input(
            41,
            match reset() {
                wire::Mutation::Input { input, .. } => input,
                _ => unreachable!(),
            },
        )
        .unwrap();
    peer.exited();
    assert!(broker.poll().is_empty());
    assert!(broker.failure().is_none());
    assert!(!broker.progress.pending.as_ref().unwrap().reported);

    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Rejected {
                error: wire::Failure::new(
                    wire::FailureKind::StaleBinding,
                    "revoked before dispatch",
                ),
            },
            status: status(wire::BindingPhase::Retired),
        },
    });
    let mut stopped = status(wire::BindingPhase::Retired);
    stopped.run = wire::RunPhase::Stopping;
    peer.send(wire::HelperFrame {
        notice_seq: 4,
        notice: wire::Notice::Stopped { status: stopped },
    });
    peer.eof();
    let events = broker.poll();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                BrokerEvent::Completed {
                    op_id: 2,
                    outcome: wire::Outcome::Rejected { .. },
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, BrokerEvent::Unknown { .. } | BrokerEvent::Fault))
    );
    assert!(broker.progress.stopped && broker.failure().is_none());
    assert!(
        matches!(broker.shutdown_cleanup(), CleanupResult::Pending { .. }),
        "the simulated exit wake is not the retained process exit proof"
    );
}

#[test]
fn reader_eof_still_faults_promptly_without_terminal_proof() {
    let (mut broker, peer) = supervisor();
    broker.progress.pending = Some(pending_operation(2, reset(), false));
    peer.eof();
    let events = broker.poll();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, BrokerEvent::Fault))
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, BrokerEvent::Unknown { op_id: 2, .. }))
            .count(),
        1
    );
    assert!(matches!(broker.cleanup(41), CleanupResult::Pending { .. }));
    assert!(broker.poll().is_empty(), "no duplicate unknown result");
}
