//! Actual actor/slot/mailbox cancellation with owned hidden HWNDs and a bounded
//! controlled PCM producer. No WASAPI device, physical input, or visible UI.
use super::*;
use windows::core::w;

#[path = "audio_start_tests.rs"]
mod start;

struct Window(Option<HWND>);
impl Window {
    fn new() -> Self {
        // SAFETY: a never-shown, nonactivating window owned by this test thread.
        Self(Some(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Audio authority fixture"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                90,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        }))
    }
    fn close(&mut self) {
        if let Some(window) = self.0.take() {
            // SAFETY: destroy only our own hidden window on its creating thread.
            unsafe { DestroyWindow(window).unwrap() };
        }
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        self.close();
    }
}

fn host(
    window: &Window,
) -> (
    Runtime,
    mpsc::Receiver<Outbound>,
    mpsc::Receiver<crate::audio::Delivery>,
    u64,
    u64,
    TrackedWindow,
) {
    let (mut host, peer, control, _) = broker_runtime(false, false);
    host.input_broker.take();
    drop(peer);
    host.state = SessionState::new(1).unwrap();
    host.app_audio = true;
    let connection = host.state.connect("audio authority oracle".into()).unwrap();
    let target = host.tracker.track(window.0.unwrap()).unwrap();
    host.catalog.authorize(target.clone(), false).unwrap();
    let app_id = host.catalog.members[&target.id().value()].app_id;
    let attachment = host
        .state
        .attach(
            connection,
            ViewTarget::Window {
                app_id,
                window_id: target.id().value(),
            },
        )
        .unwrap()
        .id;
    let (audio, packets) = mpsc::channel(4);
    host.clients.get_mut(&connection).unwrap().audio =
        crate::audio::DirectAudioTx::from_channel(audio);
    (host, control, packets, connection, attachment, target)
}

#[test]
fn transient_catalog_observation_keeps_the_original_audio_generation_and_input_lease() {
    if native_test_desktop::isolated(
        "runtime::cleanup::tests::audio_authority_tests::transient_catalog_observation_keeps_the_original_audio_generation_and_input_lease",
    ) {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let window = Window::new();
    let (mut host, mut controls, mut packets, connection, attachment, target) = host(&window);
    let capture = host
        .audio
        .test_capture(connection, attachment, target.clone());
    let lease = host.state.snapshot().lease;
    let original = target.snapshot().unwrap();
    capture.publish(1);
    host.advance_audio();
    let first = packets.try_recv().unwrap();
    assert!(*first.allowed.borrow());
    assert!(
        matches!(controls.try_recv().unwrap(), Outbound::Control(ServerEvent::AppAudioStarted { generation, .. }) if generation == capture.scope.generation)
    );
    assert!(controls.try_recv().is_err());

    // This is precisely the previous overbroad cancellation condition: a real
    // scope is retained, but the whole desktop has not yet finished observation.
    host.observed = host.tracker.revision().saturating_sub(1);
    host.observation_recovery = Some(ObservationRecovery::new(Instant::now()));
    let pending_revision = host.observed;
    capture.publish(2);
    host.advance_audio();
    assert!(
        host.observation_recovery.is_some(),
        "advancing an admitted capture must not drive whole-desktop recovery"
    );
    assert_eq!(host.observed, pending_revision);
    let during = packets.try_recv().unwrap();
    assert_eq!(
        during.frame.header().generation,
        first.frame.header().generation
    );
    assert_eq!(during.frame.header().sequence, 2);
    assert!(*during.allowed.borrow() && *first.allowed.borrow());
    assert!(
        controls.try_recv().is_err(),
        "no stop or restart during observation"
    );

    host.observed = host.tracker.revision();
    host.observation_recovery = None;
    capture.publish(3);
    host.advance_audio();
    let recovered = packets.try_recv().unwrap();
    assert_eq!(
        recovered.frame.header().generation,
        first.frame.header().generation
    );
    assert_eq!(recovered.frame.header().sequence, 3);
    assert_eq!(host.state.snapshot().lease, lease);
    let now = target.snapshot().unwrap();
    assert_eq!(
        (now.id, now.pid, now.hwnd, now.foreground),
        (
            original.id,
            original.pid,
            original.hwnd,
            original.foreground
        )
    );
    assert!(controls.try_recv().is_err());

    host.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(72).unwrap(),
            command: Command::ReturnLocal {
                expected_revision: host.authority.info().revision,
            },
        },
    });
    assert!(!*first.allowed.borrow() && !*during.allowed.borrow() && !*recovered.allowed.borrow());
    assert!(
        !host.audio.is_empty(),
        "revocation is not native worker exit"
    );
    // Even an unrelated later successful observation cannot renew an old grant.
    host.authority = crate::windows_session::tests::local_granted();
    capture.publish(4);
    host.advance_audio();
    assert!(packets.try_recv().is_err());
    assert!(!*first.allowed.borrow());
    capture.finish();
    host.advance_audio();
    assert!(host.audio.is_empty());
}

#[test]
fn established_audio_still_revokes_queued_samples_for_actual_scope_changes() {
    if native_test_desktop::isolated(
        "runtime::cleanup::tests::audio_authority_tests::established_audio_still_revokes_queued_samples_for_actual_scope_changes",
    ) {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    for cause in 0..9 {
        let mut window = Window::new();
        let (mut host, _controls, mut packets, connection, attachment, target) = host(&window);
        let capture = host
            .audio
            .test_capture(connection, attachment, target.clone());
        capture.publish(1);
        host.advance_audio();
        let old = packets.try_recv().unwrap();
        capture.publish(2);
        match cause {
            0 => {
                host.clients.remove(&connection);
            }
            1 => {
                host.state.detach(connection, attachment).unwrap();
            }
            2 => {
                host.catalog.members.remove(&target.id().value());
            }
            3 => {
                host.catalog
                    .members
                    .get_mut(&target.id().value())
                    .unwrap()
                    .app_id += 1;
            }
            4 => {
                host.catalog
                    .members
                    .get_mut(&target.id().value())
                    .unwrap()
                    .role = WindowRole::Owned;
            }
            5 => {
                host.catalog_fault = Some(Runtime::failure(
                    ErrorCode::Platform,
                    "terminal observation failure",
                ));
            }
            6 => {
                host.input_desktop
                    .test_set_state(anyremote_session::InputDesktopState::Unknown);
            }
            7 => {
                window.close();
            }
            8 => {
                host.app_audio = false;
            }
            _ => unreachable!(),
        }
        host.advance_audio();
        assert!(
            !*old.allowed.borrow(),
            "queued grant was not revoked for cause {cause}"
        );
        assert!(
            packets.try_recv().is_err(),
            "queued PCM escaped cause {cause}"
        );
        assert!(!host.audio.is_empty());
        capture.finish();
        host.advance_audio();
        assert!(host.audio.is_empty());
    }
}

#[test]
fn microphone_scope_uses_live_selection_and_lifetime_without_cached_foreground() {
    if native_test_desktop::isolated(
        "runtime::cleanup::tests::audio_authority_tests::microphone_scope_uses_live_selection_and_lifetime_without_cached_foreground",
    ) {
        return;
    }
    // The local InputController is constructed but never reset or used. It
    // deliberately remains on Default; native input authority is not weakened.
    let _apartment = native::Apartment::new().unwrap();
    let window = Window::new();
    let (mut host, _controls, _packets, connection, attachment, target) = host(&window);
    let identity = host
        .state
        .attachment(connection, attachment)
        .unwrap()
        .clone();
    let family = host.catalog.family(target.id().value()).unwrap();
    let previous = target.snapshot().unwrap();
    let stream = WindowStream::new(
        identity.clone(),
        &target,
        &family,
        host.worker.clone(),
        false,
    )
    .unwrap();
    host.active = Some(ActiveAttachment {
        identity,
        view: ViewResources::Window(Box::new(WindowView {
            input: InputController::new(target.clone()).unwrap(),
            drag_visual_press: None,
            pending_thread_drag: None,
            input_epoch_floor: 0,
            target: target.clone(),
            previous,
            family_foreground: false,
            stream,
        })),
    });
    host.observation_recovery = Some(ObservationRecovery::new(Instant::now()));
    host.observed = host.tracker.revision().saturating_sub(1);
    host.catalog
        .members
        .get_mut(&target.id().value())
        .unwrap()
        .snapshot
        .foreground = false;
    let (root, family) = host
        .retained_microphone_family(connection, attachment)
        .unwrap();
    assert!(host.observation_recovery.is_some());
    assert_eq!(root.id(), target.id());
    assert_eq!(family.len(), 1);
    // This only validates the actor scope. The actual native microphone guard
    // independently rejects this hidden, nonforeground HWND (manager tests).
    host.catalog
        .members
        .get_mut(&target.id().value())
        .unwrap()
        .snapshot
        .foreground = true;
    assert!(
        host.retained_microphone_family(connection, attachment)
            .is_ok()
    );
    let active = host.active.take().unwrap();
    assert!(
        host.retained_microphone_family(connection, attachment)
            .is_err()
    );
    host.active = Some(active);
    host.catalog
        .members
        .get_mut(&target.id().value())
        .unwrap()
        .app_id += 1;
    assert!(
        host.retained_microphone_family(connection, attachment)
            .is_err()
    );
}
