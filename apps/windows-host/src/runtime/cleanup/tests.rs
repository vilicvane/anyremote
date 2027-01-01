use super::*;

#[path = "catalog_asset_tests.rs"]
mod catalog_asset_tests;

#[path = "catalog_snapshot_tests.rs"]
mod catalog_snapshot_tests;

#[path = "launcher_icon_tests.rs"]
mod launcher_icon_tests;

#[path = "outbound_tests.rs"]
mod outbound_tests;

#[path = "app_grant_tests.rs"]
mod app_grant_tests;

#[path = "audio_authority_tests.rs"]
mod audio_authority_tests;

#[path = "desktop_access_tests.rs"]
mod desktop_access_tests;

#[path = "native_test_desktop.rs"]
pub(crate) mod native_test_desktop;

#[path = "parallel_view_tests.rs"]
mod parallel_view_tests;

#[path = "attach_observation_tests.rs"]
mod attach_observation_tests;

#[path = "closed_stderr.rs"]
mod closed_stderr;

#[path = "viewport_acceptance.rs"]
mod viewport_acceptance;

fn selections(events: &[ServerEvent]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ViewSelected {
                request_id,
                attachment,
            } => Some((request_id.get(), *attachment)),
            _ => None,
        })
        .collect()
}

fn drive_pending_selection(host: &mut Runtime) {
    // Follow the actor's observe -> advance order, preserving the single request
    // and its original deadline even when discovery needs another native event.
    while let Some(deadline) = host.view_selection_deadline() {
        let wake = host.tracker.revision();
        host.observe();
        host.advance_view_selection();
        if host.view_selection_deadline().is_none() {
            break;
        }
        let next = host
            .observation_recovery
            .as_ref()
            .map_or(deadline, |recovery| recovery.next.min(deadline));
        host.tracker
            .wait_for_change(wake, Some(next.saturating_duration_since(Instant::now())))
            .unwrap();
    }
}

fn pending() -> CleanupResult {
    CleanupResult::Pending {
        error: Runtime::failure(ErrorCode::CleanupPending, "capture remains active"),
    }
}

#[test]
fn available_binding_does_not_complete_a_session_before_owner_termination() {
    let high_pending = CleanupResult::Pending {
        error: Runtime::failure(
            ErrorCode::CleanupPending,
            "owner Stopped or exit is unconfirmed",
        ),
    };
    let mut state = SessionState::new(1).unwrap();
    let connection = state.connect("client".into()).unwrap();
    let attachment = state
        .attach(connection, ViewTarget::Desktop { display_id: 1 })
        .unwrap()
        .id;
    state.claim_control(connection, attachment).unwrap();
    state.begin_release(attachment).unwrap();
    state.confirm_released(attachment).unwrap();
    assert_eq!(state.snapshot().lease, LeaseState::Available);
    assert_eq!(
        combine_terminal_cleanup(CleanupResult::Complete, high_pending.clone()),
        high_pending
    );
    assert_eq!(
        combine_terminal_cleanup(CleanupResult::Complete, CleanupResult::Complete),
        CleanupResult::Complete
    );
}

#[test]
fn owner_exit_cannot_hide_local_or_text_cleanup_failure() {
    let local_pending = pending();
    assert_eq!(
        combine_terminal_cleanup(local_pending.clone(), CleanupResult::Complete),
        local_pending
    );
    assert_eq!(
        combine_terminal_cleanup(local_pending.clone(), pending()),
        local_pending
    );
}

#[test]
fn unrelated_wakes_do_not_retry_pending_cleanup() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, true, 0);
    assert!(recovery.due(start, 7, true, 0, false));
    recovery.pending(start, pending());
    assert!(!recovery.due(start + Duration::from_millis(1), 7, true, 0, false));
    assert!(recovery.due(start + Duration::from_millis(10), 7, true, 0, false));
}

#[test]
fn capture_events_and_explicit_retries_cannot_renew_the_cleanup_budget() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, true, 0);
    recovery.pending(start, pending());
    let late = start + Duration::from_millis(995);
    assert!(recovery.due(late, 8, true, 0, false));
    recovery.pending(late, pending());
    assert_eq!(recovery.next(), Some(start + RETRY_BUDGET));

    let end = start + RETRY_BUDGET;
    assert!(recovery.due(end, 8, true, 0, false));
    recovery.pending(end, pending());
    assert_eq!(recovery.next(), None);
    assert!(!recovery.due(end + Duration::from_secs(10), 8, true, 0, false));

    // A later event or a new attach can observe release, without starting polling again.
    assert!(recovery.due(end + Duration::from_secs(10), 9, true, 0, false));
    recovery.pending(end + Duration::from_secs(10), pending());
    assert_eq!(recovery.next(), None);
    assert!(recovery.due(end + Duration::from_secs(11), 9, true, 0, true));
    recovery.pending(end + Duration::from_secs(11), pending());
    assert_eq!(recovery.next(), None);
}

#[test]
fn late_text_completion_wakes_cleanup_without_a_window_event() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, false, 0);
    recovery.pending(start + RETRY_BUDGET, pending());
    assert_eq!(recovery.next(), None);
    assert!(!recovery.due(start + Duration::from_secs(2), 7, false, 0, false));
    assert!(recovery.due(start + Duration::from_secs(3), 7, true, 0, false));
}

#[test]
fn late_broker_notice_wakes_expired_cleanup_with_the_same_window_revision() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, true, 2);
    recovery.pending(start + RETRY_BUDGET, pending());
    let late = start + RETRY_BUDGET * 2;
    assert!(!recovery.due(late, 7, true, 2, false));
    assert!(recovery.due(late, 7, true, 3, false));
    recovery.pending(late, pending());
    assert_eq!(
        recovery.next(),
        None,
        "a notice does not renew the retry budget"
    );
}

#[test]
fn rejected_reclaims_and_disconnect_preserve_cleanup_owner_and_expired_budget() {
    let mut state = SessionState::new(1).unwrap();
    let connection = state.connect("old controller".into()).unwrap();
    let next_connection = state.connect("waiting controller".into()).unwrap();
    let attachment = state
        .attach(connection, ViewTarget::Desktop { display_id: 1 })
        .unwrap()
        .id;
    let next_attachment = state
        .attach(next_connection, ViewTarget::Desktop { display_id: 1 })
        .unwrap()
        .id;
    state.claim_control(connection, attachment).unwrap();
    state.begin_release(attachment).unwrap();
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(attachment, start, 7, true, 0);
    recovery.pending(start + RETRY_BUDGET, pending());

    for seconds in 2..5 {
        assert!(state.claim_control(connection, attachment).is_err());
        assert!(
            state
                .claim_control(next_connection, next_attachment)
                .is_err()
        );
        assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
        let now = start + Duration::from_secs(seconds);
        assert!(!recovery.due(now, 7, true, 0, false));
        assert!(recovery.due(now, 7, true, 0, true));
        recovery.pending(now, pending());
        assert_eq!(recovery.next(), None);
    }

    assert_eq!(state.disconnect(connection), Some(attachment));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(
        state
            .claim_control(next_connection, next_attachment)
            .is_err()
    );
    assert!(matches!(
        recover_lease(&mut state, attachment, pending(), || Ok(())),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Complete
    ));
    state.select(next_connection, next_attachment).unwrap();
    state
        .claim_control(next_connection, next_attachment)
        .unwrap();
}

fn releasing() -> (SessionState, u64) {
    let mut state = SessionState::new(1).unwrap();
    let connection = state.connect("test".into()).unwrap();
    let attachment = state
        .attach(
            connection,
            ViewTarget::Window {
                app_id: 1,
                window_id: 2,
            },
        )
        .unwrap();
    state.claim_control(connection, attachment.id).unwrap();
    state.detach(connection, attachment.id).unwrap();
    state.disconnect(connection);
    (state, attachment.id)
}

#[test]
fn detached_recovery_requires_both_native_and_text_cleanup() {
    let (mut state, attachment) = releasing();
    let result = recover_lease(&mut state, attachment, CleanupResult::Complete, || {
        anyhow::bail!("retained capture has not ended")
    });
    assert!(matches!(result, CleanupResult::Pending { .. }));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, pending(), || Ok(())),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Complete
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Available);
}

#[test]
fn stale_cleanup_cannot_confirm_another_lease_or_complete_twice() {
    let (mut state, attachment) = releasing();
    assert!(matches!(
        recover_lease(&mut state, attachment + 1, CleanupResult::Complete, || Ok(
            ()
        )),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Complete
    ));
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Pending { .. }
    ));
}

pub(in super::super) fn broker_runtime(
    live: bool,
    release: bool,
) -> (
    Runtime,
    crate::input_broker::tests::TestPeer,
    mpsc::Receiver<Outbound>,
    u64,
) {
    broker_runtime_with_supervisor(live, release, crate::input_broker::tests::supervisor())
}

fn broker_runtime_with_supervisor(
    live: bool,
    release: bool,
    supervisor: (InputBroker, crate::input_broker::tests::TestPeer),
) -> (
    Runtime,
    crate::input_broker::tests::TestPeer,
    mpsc::Receiver<Outbound>,
    u64,
) {
    // Read-only observers and an inert pipe worker: no windows are shown,
    // no media is captured and no elevated/native input process is launched.
    let (broker, peer) = supervisor;
    let broker = Rc::new(RefCell::new(broker));
    let (events, received) = mpsc::channel(16);
    let (media, _media_receiver) = mpsc::channel(1);
    let mut state = SessionState::new(1).unwrap();
    let connection = state.connect("broker cleanup test".into()).unwrap();
    let worker = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
    let mut runtime = Runtime {
        tracker: WindowTracker::new().unwrap(),
        catalog: Catalog::default(),
        eligibility_cache: Default::default(),
        directory_cache: Default::default(),
        display_generation: 0,
        observed: 0,
        last_observe_at: None,
        deferred_observe_at: None,
        force_catalog_observe: false,
        observation_generation: 0,
        observed_desktop_revision: None,
        announced: HashMap::new(),
        clients: HashMap::from([(
            connection,
            Client {
                peer: "test-peer".into(),
                events: events.into(),
                media,
                persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                audio: crate::audio::DirectAudioTx::from_channel(mpsc::channel(4).0),
                microphone: tokio::sync::watch::channel(None).0,
                cancellation: Cancellation::new().unwrap(),
                telemetry: None,
            },
        )]),
        state,
        active: None,
        retained_drag: None,
        drag_boosted_attachment: None,
        parallel: Default::default(),
        media_routes: media_routes::Routes::new(worker.clone(), true, false, 0),
        video_codecs: vec![anyremote_session::media::VideoCodec::H264],
        worker,
        worker_error: None,
        diagnostics: false,
        thread_id: 0,
        failed_clients: Vec::new(),
        activation: None,
        workspace_launch: None,
        elevating_launches: HashMap::new(),
        launch_handoffs: HashMap::new(),
        handoff_adopted_apps: std::collections::BTreeMap::new(),
        viewport: Default::default(),
        hit_tests: hit_test::Worker::new(0).unwrap(),
        input_scene_generation: 0,
        assets: catalog_assets::Assets::new(true).unwrap(),
        asset_changes: None,
        attention: None,
        audio: crate::audio::Audio::new().unwrap(),
        pending_audio_starts: HashMap::new(),
        next_tray_audio_attachment: audio::TRAY_AUDIO_ATTACHMENT_BASE,
        app_audio: false,
        microphone_endpoint: None,
        microphone: crate::microphone::Microphone::new().unwrap(),
        session_microphone: None,
        clipboard_exchange: super::super::exchange::Exchanges::new(false),
        allow_passkey: false,
        observation_recovery: None,
        pending_attaches: Default::default(),
        catalog_fault: None,
        text: TextHost::new(None),
        applications: Applications::new(None, 0, WAKE, Default::default()).unwrap(),
        application_fault: None,
        authority: crate::windows_session::tests::local_granted(),
        input_desktop: super::super::desktop_state::Observer::test_default(),
        last_desktop_recheck_at: None,
        desktop_ready_revision: Some(1),
        desktop_ready_announced: Some(1),
        last_ordinary_owner: None,
        uac_target: tokio::sync::watch::channel(None).0,
        clipboard_sync_allowed: tokio::sync::watch::channel(false).0,
        shutdown_reason: std::sync::Arc::new(std::sync::Mutex::new(b"session closed")),
        tray: crate::tray::TrayHost::disabled().unwrap(),
        notifications: crate::notifications::NotificationHost::disabled().unwrap(),
        media_controls: crate::media_controls::MediaControlsHost::inert().unwrap(),
        last_hover_wheel_reject_log: None,
        occluded_attachments: Default::default(),
        last_tray_interaction: None,
        cursor: crate::cursor::Watcher::default(),
        displays: DisplayTracker::new().unwrap(),
        desktop_authorized: live,
        workspace_drag: false,
        display_targets: Vec::new(),
        announced_displays: Vec::new(),
        display_fault: None,
        display_recovery: None,
        cleanup_recovery: None,
        input_broker: Some(broker.clone()),
        broker_work: None,
        broker_queue: high_input::PendingRequests::default(),
        broker_attempt: 1,
        broker_attach_wait: None,
        last_stall_dump: None,
        watchdog: None,
        trust: None,
    };
    let display = if live {
        let target = runtime
            .displays
            .refresh()
            .unwrap()
            .into_iter()
            .next()
            .expect("test display");
        Some(target)
    } else {
        None
    };
    let identity = runtime
        .state
        .attach(
            connection,
            ViewTarget::Desktop {
                display_id: display.as_ref().map_or(1, |display| display.id().value()),
            },
        )
        .unwrap();
    runtime
        .state
        .claim_control(connection, identity.id)
        .unwrap();
    if let Some(target) = display {
        let input = InputBroker::controller(&broker, 41).unwrap();
        let stream =
            DesktopStream::new(identity.clone(), &target, runtime.worker.clone(), false).unwrap();
        runtime.active = Some(ActiveAttachment {
            identity: identity.clone(),
            view: ViewResources::Desktop(Box::new(DesktopView {
                target,
                input: DesktopInputOwner::Broker(input),
                stream,
            })),
        });
        if release {
            assert!(matches!(
                runtime.release_view(),
                CleanupResult::Pending { .. }
            ));
        }
    } else {
        broker.borrow_mut().release(41, true).unwrap();
        runtime.state.detach(connection, identity.id).unwrap();
    }
    if !release {
        return (runtime, peer, received, identity.id);
    }
    let now = Instant::now();
    let mut recovery = CleanupRecovery::new(
        identity.id,
        now - RETRY_BUDGET * 2,
        runtime.tracker.revision(),
        true,
        runtime.broker_notice(),
    );
    recovery.pending(now, pending());
    assert_eq!(recovery.next(), None);
    runtime.cleanup_recovery = Some(recovery);
    (runtime, peer, received, identity.id)
}

#[test]
fn observing_display_scale_for_apps_preserves_the_desktop_grant_boundary() {
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, _peer, mut received, _) = broker_runtime(false, false);
    let connection = *runtime.clients.keys().next().unwrap();
    let id = RequestId::new(1).unwrap();
    runtime
        .desktop_control(
            connection,
            &ControlRequest {
                id,
                command: Command::ListDisplays,
            },
        )
        .unwrap();
    assert!(matches!(received.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Displays { displays, .. }) if displays.is_empty()));
    let result = runtime.desktop_control(
        connection,
        &ControlRequest {
            id,
            command: Command::AttachDesktop { display_id: 1 },
        },
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("not authorized locally")
    );
}

#[test]
fn runtime_late_broker_release_and_changed_publish_completed_live_lease() {
    use crate::broker_protocol as wire;
    if native_test_desktop::isolated(
        "runtime::cleanup::tests::runtime_late_broker_release_and_changed_publish_completed_live_lease",
    ) {
        return;
    }
    // Only broker/media test doubles are used. A private non-input desktop
    // keeps unrelated tests' WinEvents from masking the actual broker wake.
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    for asynchronous in [false, true] {
        let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, true);
        while received.try_recv().is_ok() {}
        assert!(matches!(
            peer.commands.try_recv().unwrap(),
            wire::HostFrame::Operation {
                op_id: 2,
                command: wire::Mutation::Release { .. }
            }
        ));
        assert!(
            runtime.broker_work.is_none(),
            "release_view owns this operation without a network request"
        );
        runtime.poll_broker();
        assert!(matches!(
            runtime.poll_cleanup(false),
            CleanupResult::Pending { .. }
        ));
        let started = runtime.cleanup_recovery.as_ref().unwrap().started;
        let connection = runtime.active.as_ref().unwrap().identity.connection_id;
        runtime.message(Message::Input {
            connection,
            request: InputRequest {
                gesture: None,
                observe_root_drag: None,
                observe_root_resize: false,
                id: RequestId::new(500).unwrap(),
                attachment,
                command: InputCommand::Release,
            },
        });
        let recovery = runtime.cleanup_recovery.as_ref().unwrap();
        assert_eq!(recovery.started, started);
        assert_eq!(recovery.next(), None);
        assert!(
            matches!(&recovery.result, CleanupResult::Pending { error }
            if error.message.contains("operation outcome is still pending")),
            "explicit Release must reobserve instead of returning the old cached failure"
        );
        assert!(
            peer.commands.try_recv().is_err(),
            "the pending Release is not replayed"
        );
        assert!(
            matches!(received.try_recv().unwrap(), Outbound::Input(ServerEvent::InputResult {
            request_id, outcome: InputOutcome::Rejected { .. }, ..
        }) if request_id == RequestId::new(500).unwrap())
        );
        let revision = runtime.tracker.revision();
        let mut binding = runtime
            .input_broker
            .as_ref()
            .unwrap()
            .borrow()
            .status()
            .unwrap()
            .clone();
        binding.phase = if asynchronous {
            wire::BindingPhase::Releasing
        } else {
            wire::BindingPhase::Bound
        };
        binding.cleanup = Some(if asynchronous {
            wire::Cleanup::Pending {
                error: wire::Failure::new(wire::FailureKind::CleanupPending, "capture still held"),
            }
        } else {
            wire::Cleanup::Complete {}
        });
        peer.send(wire::HelperFrame {
            notice_seq: 3,
            notice: wire::Notice::Completed {
                op_id: 2,
                outcome: wire::Outcome::Accepted {
                    value: wire::Value::ReleaseStarted {},
                },
                status: wire::Status {
                    run: wire::RunPhase::Allowed,
                    binding: Some(binding.clone()),
                },
            },
        });
        runtime.poll_broker();
        if asynchronous {
            assert!(matches!(
                runtime.poll_cleanup(false),
                CleanupResult::Pending { .. }
            ));
            assert_eq!(
                runtime.cleanup_recovery.as_ref().unwrap().next(),
                None,
                "a broker event does not renew the elapsed fallback budget"
            );
            binding.phase = wire::BindingPhase::Bound;
            binding.cleanup = Some(wire::Cleanup::Complete {});
            peer.send(wire::HelperFrame {
                notice_seq: 4,
                notice: wire::Notice::Changed {
                    reason: wire::ChangeReason::CleanupProgress,
                    status: wire::Status {
                        run: wire::RunPhase::Allowed,
                        binding: Some(binding),
                    },
                },
            });
            runtime.poll_broker();
        }
        assert_eq!(
            runtime.tracker.revision(),
            revision,
            "no local tracker event can mask the broker wake"
        );
        if !asynchronous {
            runtime.message(Message::Input {
                connection,
                request: InputRequest {
                    gesture: None,
                    observe_root_drag: None,
                    observe_root_resize: false,
                    id: RequestId::new(501).unwrap(),
                    attachment,
                    command: InputCommand::Release,
                },
            });
        }
        assert!(matches!(
            runtime.poll_cleanup(false),
            CleanupResult::Complete
        ));
        assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
        let mut complete_states = 0;
        let mut available_leases = 0;
        let mut completed_replies = 0;
        while let Ok(event) = received.try_recv() {
            match event {
                Outbound::Input(ServerEvent::InputState {
                    attachment: id,
                    cleanup: Some(CleanupResult::Complete),
                    resume_after_mapping: Some(0),
                    ..
                }) if id == attachment => complete_states += 1,
                Outbound::Control(ServerEvent::Lease {
                    lease: LeaseState::Available,
                }) => available_leases += 1,
                Outbound::Input(ServerEvent::InputResult {
                    request_id,
                    outcome: InputOutcome::Accepted,
                    cleanup: Some(CleanupResult::Complete),
                    ..
                }) if request_id == RequestId::new(501).unwrap() => completed_replies += 1,
                _ => {}
            }
        }
        assert_eq!(complete_states, 1);
        assert_eq!(available_leases, 1);
        assert_eq!(completed_replies, usize::from(!asynchronous));
        assert!(matches!(
            runtime.poll_cleanup(false),
            CleanupResult::Complete
        ));
        assert!(received.try_recv().is_err(), "completion is published once");
        // Retire the synthetic binding explicitly so teardown does not leave
        // a fake pending controller or emit a misleading cleanup diagnostic.
        drop(runtime.active.take());
        let mut binding = runtime
            .input_broker
            .as_ref()
            .unwrap()
            .borrow()
            .status()
            .unwrap()
            .clone();
        binding.phase = wire::BindingPhase::Retired;
        peer.send(wire::HelperFrame {
            notice_seq: runtime.broker_notice() + 1,
            notice: wire::Notice::Changed {
                reason: wire::ChangeReason::CleanupProgress,
                status: wire::Status {
                    run: wire::RunPhase::Allowed,
                    binding: Some(binding),
                },
            },
        });
        runtime.poll_broker();
        assert!(
            runtime
                .input_broker
                .as_ref()
                .unwrap()
                .borrow()
                .switch_ready()
        );
    }
}

#[test]
fn runtime_adopts_helper_cleanup_and_publishes_completion_without_another_release() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, false);
    let connection = runtime.active.as_ref().unwrap().identity.connection_id;
    runtime.message(Message::Input {
        connection,
        request: InputRequest {
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            id: RequestId::new(600).unwrap(),
            attachment,
            command: InputCommand::Button {
                epoch: 7,
                mapping_id: 1,
                point: [0, 0],
                button: anyremote_session::Button::Left,
                down: false,
            },
        },
    });
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Operation {
            op_id: 2,
            command: wire::Mutation::Input { .. }
        }
    ));
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Releasing;
    binding.cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(
            wire::FailureKind::CleanupPending,
            "native cancellation pending",
        ),
    });
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Rejected {
                error: wire::Failure::new(wire::FailureKind::Native, "native operation failed"),
            },
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    runtime.poll_broker();
    assert_eq!(
        runtime.state.snapshot().lease,
        LeaseState::Releasing { attachment }
    );
    assert!(runtime.cleanup_recovery.is_some());
    assert!(
        peer.commands.try_recv().is_err(),
        "adopting native cleanup sends no Release"
    );
    while received.try_recv().is_ok() {}
    binding.phase = wire::BindingPhase::Bound;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 4,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });
    runtime.poll_broker();
    assert!(matches!(
        runtime.poll_cleanup(false),
        CleanupResult::Complete
    ));
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(
        matches!(received.try_recv().unwrap(), Outbound::Input(ServerEvent::InputState {
        attachment: id, cleanup: Some(CleanupResult::Complete), ..
    }) if id == attachment)
    );
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Lease {
            lease: LeaseState::Available
        })
    ));
    assert!(
        peer.commands.try_recv().is_err(),
        "completion does not start another native release"
    );
    assert!(received.try_recv().is_err());
    retire_synthetic_binding(&mut runtime, &peer);
}

#[test]
fn explicit_broker_release_reobserves_once_without_a_notice_driven_retry_loop() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, true);
    peer.commands.try_recv().unwrap();
    while received.try_recv().is_ok() {}
    let started = runtime.cleanup_recovery.as_ref().unwrap().started;
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Releasing;
    binding.cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(
            wire::FailureKind::CleanupPending,
            "native cancellation pending",
        ),
    });
    let completed = |op_id, notice_seq, binding| wire::HelperFrame {
        notice_seq,
        notice: wire::Notice::Completed {
            op_id,
            outcome: wire::Outcome::Accepted {
                value: wire::Value::ReleaseStarted {},
            },
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    };
    peer.send(completed(2, 3, binding.clone()));
    runtime.poll_broker();
    runtime.poll_cleanup(false);
    assert!(peer.commands.try_recv().is_err());
    let connection = runtime.active.as_ref().unwrap().identity.connection_id;
    runtime.message(Message::Input {
        connection,
        request: InputRequest {
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            id: RequestId::new(601).unwrap(),
            attachment,
            command: InputCommand::Release,
        },
    });
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Operation {
            op_id: 3,
            command: wire::Mutation::Release {
                binding_id: 41,
                mode: wire::ReleaseMode::KeepBinding
            }
        }
    ));
    assert!(
        runtime.broker_work.is_some(),
        "the explicit request retains its reply route"
    );
    peer.send(completed(3, 4, binding.clone()));
    runtime.poll_broker();
    for _ in 0..3 {
        assert!(matches!(
            runtime.poll_cleanup(false),
            CleanupResult::Pending { .. }
        ));
    }
    let recovery = runtime.cleanup_recovery.as_ref().unwrap();
    assert_eq!(recovery.started, started);
    assert_eq!(recovery.next(), None);
    assert!(
        peer.commands.try_recv().is_err(),
        "the Completed notice cannot schedule another Release"
    );
    assert!(
        matches!(received.try_recv().unwrap(), Outbound::Input(ServerEvent::InputResult {
        request_id, outcome: InputOutcome::Rejected { error }, cleanup: Some(CleanupResult::Pending { .. }), ..
    }) if request_id == RequestId::new(601).unwrap() && error.code == ErrorCode::CleanupPending)
    );
    assert!(
        received.try_recv().is_err(),
        "one explicit request has one terminal result"
    );
    retire_synthetic_binding(&mut runtime, &peer);
}

fn retire_synthetic_binding(runtime: &mut Runtime, peer: &crate::input_broker::tests::TestPeer) {
    use crate::broker_protocol as wire;
    drop(runtime.active.take());
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Retired;
    binding.input.synchronized = false;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: runtime.broker_notice() + 1,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });
    runtime.poll_broker();
    assert!(
        runtime
            .input_broker
            .as_ref()
            .unwrap()
            .borrow()
            .switch_ready()
    );
}

#[test]
fn runtime_late_broker_retirement_releases_detached_lease_after_retry_budget() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let (mut runtime, peer, mut received, attachment) = broker_runtime(false, true);
    assert_eq!(
        runtime.state.snapshot().lease,
        LeaseState::Releasing { attachment }
    );
    assert_eq!(runtime.cleanup_recovery.as_ref().unwrap().next(), None);
    assert!(matches!(
        runtime.poll_cleanup(false),
        CleanupResult::Pending { .. }
    ));
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Retired;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });
    runtime.poll_broker();
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    // The real desktop observer may receive unrelated external notifications.
    // The deterministic reducer test above covers a strictly unchanged revision.
    assert!(matches!(
        runtime.poll_cleanup(false),
        CleanupResult::Complete
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Lease {
            lease: LeaseState::Available
        })
    ));
    assert!(received.try_recv().is_err());
}

#[test]
fn runtime_shutdown_revokes_an_available_grant_and_retains_the_owner_exit_barrier() {
    use crate::broker_protocol as wire;
    use anyremote_session::WindowsSessionState;
    let _apartment = native::Apartment::new().unwrap();
    let (mut runtime, peer, mut received, _) = broker_runtime(false, true);
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Retired;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    runtime.poll_broker();
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert_eq!(
        runtime.authority.info().state,
        WindowsSessionState::RemoteAllowed
    );
    assert_eq!(runtime.poll_cleanup(false), CleanupResult::Complete);
    while received.try_recv().is_ok() {}

    // This is the path for an initialization/Ready failure while no input lease
    // remains. Available alone cannot publish session cleanup or skip Revoke.
    runtime.retire_for_shutdown().unwrap();
    assert!(!runtime.authority.allowed());
    runtime.confirm_session_cleanup().unwrap();
    assert!(matches!(
        runtime.authority.info().cleanup,
        CleanupResult::Pending { .. }
    ));
    assert_ne!(
        runtime.authority.info().state,
        WindowsSessionState::LocalOnly
    );

    peer.send(wire::HelperFrame {
        notice_seq: 4,
        notice: wire::Notice::Stopped {
            status: wire::Status {
                run: wire::RunPhase::Stopping,
                binding: Some(binding),
            },
        },
    });
    // The inert test peer retains this real test process. Its exit notification
    // deliberately cannot substitute for the retained process being signaled.
    peer.exited();
    runtime.poll_broker();
    runtime.confirm_session_cleanup().unwrap();
    assert!(matches!(
        runtime.authority.info().cleanup,
        CleanupResult::Pending { .. }
    ));
    assert_ne!(
        runtime.authority.info().state,
        WindowsSessionState::LocalOnly
    );
    while let Ok(event) = received.try_recv() {
        assert!(!matches!(
            event,
            Outbound::Control(ServerEvent::WindowsSessionChanged { status })
                if matches!(status.cleanup, CleanupResult::Complete)
        ));
    }
}

#[test]
#[ignore = "input-free child entry used by the terminal cleanup regression"]
fn terminal_cleanup_peer_child() {
    if std::env::var_os("ANYREMOTE_CLEANUP_TEST_CHILD").is_some() {
        use std::io::Read;
        // EOF also ends normally if the parent test fails. Never kill a child.
        let _ = std::io::stdin().read(&mut [0_u8; 1]);
    }
}

#[test]
fn coordinated_shutdown_retains_late_stopped_and_actual_exit_until_stop() {
    use crate::broker_protocol as wire;
    use std::{
        io::Write,
        os::windows::{io::AsHandle, process::CommandExt},
        process::{Command, Stdio},
        sync::Arc,
    };
    let _apartment = native::Apartment::new().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::cleanup::tests::terminal_cleanup_peer_child",
            "--ignored",
        ])
        .env("ANYREMOTE_CLEANUP_TEST_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .unwrap();
    let original = Arc::new(child.as_handle().try_clone_to_owned().unwrap());
    let native_peer = crate::broker_peer::Peer::from_retained_handle(original).unwrap();
    let supervisor = crate::input_broker::tests::supervisor_for_peer(native_peer);
    let (mut runtime, peer, mut received, _) =
        broker_runtime_with_supervisor(false, true, supervisor);
    let (authority, control) = crate::windows_session::tests::coordinated();
    runtime.authority = authority;
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Retired;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    runtime.poll_broker();
    assert_eq!(runtime.poll_cleanup(false), CleanupResult::Complete);
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(runtime.authority.allowed());
    while received.try_recv().is_ok() {}
    runtime.retire_for_shutdown().unwrap();
    let deadline = Instant::now() + Duration::from_millis(20);
    let worker = std::thread::spawn(move || {
        struct StopOnDrop<'a>(&'a crate::windows_session::tests::TestControl);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let _stop_on_failure = StopOnDrop(&control);
        // Deliberately cross the real wait's absolute observation deadline.
        std::thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(40),
        );
        assert!(!control.cleaned(0), "budget expiry cannot publish Cleaned");
        assert!(child.try_wait().unwrap().is_none());
        peer.send(wire::HelperFrame {
            notice_seq: 4,
            notice: wire::Notice::Stopped {
                status: wire::Status {
                    run: wire::RunPhase::Stopping,
                    binding: Some(binding),
                },
            },
        });
        assert!(
            !control.cleaned(30),
            "Stopped without actual peer exit stays Pending"
        );
        assert!(child.try_wait().unwrap().is_none());
        child.stdin.take().unwrap().write_all(&[1]).unwrap();
        assert!(child.wait().unwrap().success());
        // This notification only wakes the runtime; production still queries
        // the independently retained original process handle in shutdown_cleanup.
        peer.exited();
        assert!(
            control.cleaned(5000),
            "late Stopped plus actual exit must signal Cleaned"
        );
        control.reset_cleaned();
        peer.exited();
        assert!(
            !control.cleaned(30),
            "terminal proof is signaled exactly once"
        );
        control.stop();
    });
    let finished = runtime.finish_cleanup_until(deadline);
    worker.join().unwrap();
    finished.unwrap();
    assert!(runtime.authority.stopping());
    assert_eq!(runtime.authority.info().cleanup, CleanupResult::Complete);
    let complete = std::iter::from_fn(|| received.try_recv().ok())
        .filter(|event| {
            matches!(event, Outbound::Control(ServerEvent::WindowsSessionChanged { status })
            if status.cleanup == CleanupResult::Complete)
        })
        .count();
    assert_eq!(complete, 1);
}

#[test]
fn standalone_shutdown_still_bounds_unknown_terminal_cleanup() {
    let _apartment = native::Apartment::new().unwrap();
    let (mut runtime, _peer, _, _) = broker_runtime(false, true);
    runtime.retire_for_shutdown().unwrap();
    let error = runtime.finish_cleanup_until(Instant::now()).unwrap_err();
    assert!(error.to_string().contains("cleanup unconfirmed"));
    assert!(matches!(
        runtime.authority.info().cleanup,
        CleanupResult::Pending { .. }
    ));
}

#[test]
fn runtime_displaced_input_routes_do_not_republish_release_or_available_leases() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    for unknown in [false, true] {
        let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, false);
        let connection = runtime.active.as_ref().unwrap().identity.connection_id;
        let button_up = || InputCommand::Button {
            epoch: 7,
            mapping_id: 1,
            point: [0, 0],
            button: anyremote_session::Button::Left,
            down: false,
        };
        let command = if unknown {
            // Also cover an in-flight request whose new claim was not yet
            // published when focus release displaced it.
            runtime.state.begin_release(attachment).unwrap();
            runtime.state.confirm_released(attachment).unwrap();
            InputCommand::Keyboard {
                sequence: 12,
                events: vec![anyremote_session::KeyboardEvent::KeyboardReset { epoch: 7 }],
            }
        } else {
            button_up()
        };
        for (id, command) in [
            (700, command),
            (701, button_up()),
            (702, InputCommand::Release),
        ] {
            runtime.message(Message::Input {
                connection,
                request: InputRequest {
                    gesture: None,
                    observe_root_drag: None,
                    observe_root_resize: false,
                    id: RequestId::new(id).unwrap(),
                    attachment,
                    command,
                },
            });
        }
        assert!(runtime.active.is_none());
        assert_eq!(
            runtime.state.snapshot().lease,
            LeaseState::Releasing { attachment }
        );
        assert!(matches!(
            peer.commands.try_recv().unwrap(),
            wire::HostFrame::Operation { op_id: 2, .. }
        ));
        while peer.commands.try_recv().is_ok() {}

        let mut rejected_queue = false;
        let mut retired = false;
        while let Ok(event) = received.try_recv() {
            match event {
                Outbound::Input(ServerEvent::InputResult {
                    request_id,
                    outcome: InputOutcome::Rejected { .. },
                    ..
                }) if request_id == RequestId::new(701).unwrap() => rejected_queue = true,
                Outbound::Control(ServerEvent::AttachmentRetired { .. }) => retired = true,
                Outbound::Control(ServerEvent::Lease { .. }) if rejected_queue && !retired => {
                    panic!("the rejected queued route republished the release path's lease")
                }
                _ => {}
            }
        }
        assert!(rejected_queue && retired);
        let mut binding = runtime
            .input_broker
            .as_ref()
            .unwrap()
            .borrow()
            .status()
            .unwrap()
            .clone();
        binding.phase = wire::BindingPhase::Retired;
        binding.cleanup = Some(wire::Cleanup::Complete {});
        let status = wire::Status {
            run: if unknown {
                wire::RunPhase::Stopping
            } else {
                wire::RunPhase::Allowed
            },
            binding: Some(binding),
        };
        peer.send(wire::HelperFrame {
            notice_seq: 3,
            notice: if unknown {
                wire::Notice::Stopped { status }
            } else {
                wire::Notice::Completed {
                    op_id: 2,
                    outcome: wire::Outcome::Rejected {
                        error: wire::Failure::new(
                            wire::FailureKind::Native,
                            "input revoked before completion",
                        ),
                    },
                    status,
                }
            },
        });
        runtime.poll_broker();
        assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
        let mut available = 0;
        let mut original_reply = 0;
        while let Ok(event) = received.try_recv() {
            match event {
                Outbound::Control(ServerEvent::Lease {
                    lease: LeaseState::Available,
                }) => available += 1,
                Outbound::Input(ServerEvent::InputResult {
                    request_id,
                    outcome: InputOutcome::Rejected { .. },
                    ..
                }) if request_id == RequestId::new(700).unwrap() => original_reply += 1,
                _ => {}
            }
        }
        assert_eq!(available, 1, "only cleanup completion publishes Available");
        assert_eq!(
            original_reply, 1,
            "the displaced route still receives one terminal result"
        );
    }
}

#[test]
fn runtime_async_release_completion_is_published_before_reply_and_queued_reset() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, false);
    let connection = runtime.active.as_ref().unwrap().identity.connection_id;
    for (id, command) in [
        (710, InputCommand::Release),
        (
            711,
            InputCommand::Keyboard {
                sequence: 12,
                events: vec![anyremote_session::KeyboardEvent::KeyboardReset { epoch: 7 }],
            },
        ),
    ] {
        runtime.message(Message::Input {
            connection,
            request: InputRequest {
                gesture: None,
                observe_root_drag: None,
                observe_root_resize: false,
                id: RequestId::new(id).unwrap(),
                attachment,
                command,
            },
        });
    }
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Operation {
            op_id: 2,
            command: wire::Mutation::Release { .. }
        }
    ));
    assert!(peer.commands.try_recv().is_err());
    while received.try_recv().is_ok() {}
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Releasing;
    binding.cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(wire::FailureKind::CleanupPending, "native release pending"),
    });
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Accepted {
                value: wire::Value::ReleaseStarted {},
            },
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    binding.phase = wire::BindingPhase::Bound;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 4,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    runtime.poll_broker();
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Input(ServerEvent::InputState {
            cleanup: Some(CleanupResult::Complete),
            ..
        })
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Lease {
            lease: LeaseState::Available
        })
    ));
    assert!(
        matches!(received.try_recv().unwrap(), Outbound::Input(ServerEvent::InputResult {
        request_id, outcome: InputOutcome::Accepted, cleanup: Some(CleanupResult::Complete), ..
    }) if request_id == RequestId::new(710).unwrap())
    );
    assert!(
        received.try_recv().is_err(),
        "queued reset is pending, never spuriously rejected"
    );
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Operation {
            op_id: 3,
            command: wire::Mutation::Input {
                input: wire::InputOp::Keyboard { sequence: 12, .. },
                ..
            }
        }
    ));
    assert!(
        peer.commands.try_recv().is_err(),
        "cleanup observation did not resend Release"
    );
    assert_eq!(
        runtime.state.snapshot().lease,
        LeaseState::Held { attachment }
    );
    binding.input.epoch = 7;
    binding.input.synchronized = true;
    binding.cleanup = None;
    peer.send(wire::HelperFrame {
        notice_seq: 5,
        notice: wire::Notice::Completed {
            op_id: 3,
            outcome: wire::Outcome::Accepted {
                value: wire::Value::Applied {
                    keyboard_sequence: Some(12),
                },
            },
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });
    runtime.poll_broker();
    assert!(
        matches!(received.try_recv().unwrap(), Outbound::Input(ServerEvent::InputResult {
        request_id, outcome: InputOutcome::Accepted, ..
    }) if request_id == RequestId::new(711).unwrap())
    );
    assert!(
        matches!(received.try_recv().unwrap(), Outbound::Control(ServerEvent::Lease {
        lease: LeaseState::Held { attachment: id }
    }) if id == attachment)
    );
    assert!(
        received.try_recv().is_err(),
        "the queued reset publishes its own claim once"
    );
    retire_synthetic_binding(&mut runtime, &peer);
}

#[test]
fn runtime_release_reply_uses_latest_cleanup_from_the_same_broker_drain() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, false);
    let connection = runtime.active.as_ref().unwrap().identity.connection_id;
    runtime.message(Message::Input {
        connection,
        request: InputRequest {
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            id: RequestId::new(720).unwrap(),
            attachment,
            command: InputCommand::Release,
        },
    });
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Operation {
            op_id: 2,
            command: wire::Mutation::Release { .. }
        }
    ));
    while received.try_recv().is_ok() {}
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Releasing;
    binding.cleanup = Some(wire::Cleanup::Pending {
        error: wire::Failure::new(wire::FailureKind::CleanupPending, "native release pending"),
    });
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Accepted {
                value: wire::Value::ReleaseStarted {},
            },
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding.clone()),
            },
        },
    });
    binding.phase = wire::BindingPhase::Bound;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 4,
        notice: wire::Notice::Changed {
            reason: wire::ChangeReason::CleanupProgress,
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });

    runtime.poll_broker();
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(runtime.cleanup_recovery.is_none());
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Input(ServerEvent::InputState {
            cleanup: Some(CleanupResult::Complete),
            ..
        })
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Lease {
            lease: LeaseState::Available
        })
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Input(ServerEvent::InputResult {
            request_id, outcome: InputOutcome::Accepted,
            cleanup: Some(CleanupResult::Complete), state: Some(state), ..
        }) if request_id == RequestId::new(720).unwrap() && !state.keyboard.synchronized
    ));
    assert!(
        received.try_recv().is_err(),
        "one completion and one terminal reply"
    );
    assert!(
        peer.commands.try_recv().is_err(),
        "the old Pending cannot start another Release"
    );
    runtime.poll_broker();
    assert!(
        runtime.cleanup_recovery.is_none(),
        "no stale completion restarts the cleanup budget"
    );
    assert!(received.try_recv().is_err());
    assert!(peer.commands.try_recv().is_err());
    retire_synthetic_binding(&mut runtime, &peer);
}

#[test]
fn runtime_release_reply_retains_combined_text_cleanup_after_helper_completion() {
    use crate::broker_protocol as wire;
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut peer, mut received, attachment) = broker_runtime(true, false);
    let connection = runtime.active.as_ref().unwrap().identity.connection_id;
    runtime.message(Message::Input {
        connection,
        request: InputRequest {
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            id: RequestId::new(730).unwrap(),
            attachment,
            command: InputCommand::Release,
        },
    });
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        wire::HostFrame::Operation {
            op_id: 2,
            command: wire::Mutation::Release { .. }
        }
    ));
    while received.try_recv().is_ok() {}
    // The native text adapter remains pending while the real Runtime and broker
    // mailbox process the completed helper operation. No TSF/native input runs.
    let text_pending = crate::text::pending_cleanup();
    runtime
        .text
        .set_cleanup_observation_for_test(attachment, text_pending.clone());
    let recovery = runtime.cleanup_recovery.as_mut().unwrap();
    recovery.started = Instant::now() - RETRY_BUDGET * 2;
    recovery.pending(Instant::now(), pending());
    let started = recovery.started;
    assert_eq!(recovery.next(), None);
    let mut binding = runtime
        .input_broker
        .as_ref()
        .unwrap()
        .borrow()
        .status()
        .unwrap()
        .clone();
    binding.phase = wire::BindingPhase::Bound;
    binding.cleanup = Some(wire::Cleanup::Complete {});
    peer.send(wire::HelperFrame {
        notice_seq: 3,
        notice: wire::Notice::Completed {
            op_id: 2,
            outcome: wire::Outcome::Accepted {
                value: wire::Value::ReleaseStarted {},
            },
            status: wire::Status {
                run: wire::RunPhase::Allowed,
                binding: Some(binding),
            },
        },
    });
    runtime.poll_broker();
    assert_eq!(
        runtime.state.snapshot().lease,
        LeaseState::Releasing { attachment }
    );
    let recovery = runtime.cleanup_recovery.as_ref().unwrap();
    assert_eq!(recovery.started, started);
    assert_eq!(recovery.next(), None);
    assert_eq!(recovery.result, text_pending);
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Input(ServerEvent::InputResult {
            request_id, outcome: InputOutcome::Rejected { error },
            cleanup: Some(cleanup), state: Some(state), ..
        }) if request_id == RequestId::new(730).unwrap() && error.code == ErrorCode::CleanupPending
            && cleanup == text_pending && !state.keyboard.synchronized
    ));
    assert!(
        received.try_recv().is_err(),
        "helper completion alone cannot publish Available or Complete"
    );
    assert!(
        peer.commands.try_recv().is_err(),
        "text pending cannot replay native Release"
    );
    assert_eq!(runtime.poll_cleanup(false), text_pending);
    assert!(received.try_recv().is_err());

    runtime
        .text
        .set_cleanup_observation_for_test(attachment, CleanupResult::Complete);
    assert_eq!(runtime.poll_cleanup(false), CleanupResult::Complete);
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(runtime.cleanup_recovery.is_none());
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Input(ServerEvent::InputState {
            cleanup: Some(CleanupResult::Complete),
            ..
        })
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Lease {
            lease: LeaseState::Available
        })
    ));
    assert!(
        received.try_recv().is_err(),
        "late text completion cannot reply to request 730 twice"
    );
    assert!(peer.commands.try_recv().is_err());
    retire_synthetic_binding(&mut runtime, &peer);
}
