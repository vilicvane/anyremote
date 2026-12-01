use super::*;
use anyremote_session::{
    ActivationOutcome, AppState, ErrorCode, Failure, InputSnapshot, KeyboardState,
    WindowsSessionState,
};

pub(super) fn allowed(generation: u64, revision: u64) -> WindowsSessionInfo {
    WindowsSessionInfo {
        windows_session_id: 1,
        session_identity: "ab".repeat(32),
        generation,
        revision,
        state: WindowsSessionState::RemoteAllowed,
        reason: None,
        cleanup: CleanupResult::Complete,
    }
}

fn changed(core: &mut ClientCore, status: WindowsSessionInfo) {
    core.server(
        ServerEvent::WindowsSessionChanged { status },
        Instant::now(),
    )
    .unwrap();
}

#[test]
fn ordinary_desktop_resume_requires_the_original_grant_retirement_and_ready_revision() {
    use crate::desktop_resume::DesktopResume;
    use anyremote_session::{InputDesktopState, RetirementReason};
    for change_grant in [false, true] {
        let mut core = tests::active();
        let original = core.attachment.clone().unwrap();
        core.retained.insert(original.id, original.clone());
        let mut resume = DesktopResume::default();
        let mut deliver = |core: &mut ClientCore, event: ServerEvent| {
            resume.observe(core, &event, |_| None);
            core.server(event, Instant::now()).unwrap();
            resume.advance(core, false).unwrap();
            core.take_effects()
        };
        let has_attach = |effects: &[Effect]| {
            effects.iter().any(|e| matches!(e, Effect::Control(request) if matches!(request.command, Command::Attach {..})))
        };
        let suspended = ServerEvent::InputDesktopChanged {
            revision: 2,
            state: InputDesktopState::WinlogonDesktop,
        };
        assert!(!has_attach(&deliver(&mut core, suspended)));
        let retired = ServerEvent::AttachmentRetired {
            attachment: original.id,
            reason: RetirementReason::Failure(Failure {
                code: ErrorCode::SessionUnavailable,
                message: "input desktop changed".into(),
            }),
            cleanup: CleanupResult::Complete,
        };
        assert!(!has_attach(&deliver(&mut core, retired)));
        if change_grant {
            assert!(!has_attach(&deliver(
                &mut core,
                ServerEvent::WindowsSessionChanged {
                    status: allowed(2, 2)
                }
            )));
        }
        assert!(!has_attach(&deliver(
            &mut core,
            ServerEvent::InputDesktopChanged {
                revision: 3,
                state: InputDesktopState::DefaultActive
            }
        )));
        assert!(!has_attach(&deliver(
            &mut core,
            ServerEvent::InputDesktopReady { revision: 2 }
        )));
        let effects = deliver(&mut core, ServerEvent::InputDesktopReady { revision: 3 });
        assert_eq!(has_attach(&effects), !change_grant);
        assert!(!effects.iter().any(|e| matches!(e, Effect::Input(_))));
    }
}

#[test]
fn interrupted_reopen_waits_for_a_fresh_barrier_and_rechecks_the_original_source() {
    use crate::desktop_resume::{DesktopResume, WindowPosition};
    use anyremote_session::{InputDesktopState, RetirementReason};
    for source_closed in [false, true] {
        let mut core = tests::active();
        let original = core.attachment.clone().unwrap();
        core.retained.insert(original.id, original.clone());
        let frame = anyremote_session::WindowFrame {
            system_caption: false,
            can_resize: true,
            can_minimize: true,
            can_maximize: false,
        };
        let mut resume = DesktopResume::default();
        let mut deliver = |core: &mut ClientCore, event: ServerEvent| {
            resume.observe(core, &event, |_| {
                Some(WindowPosition {
                    frame: Some(frame),
                    bounds: [-700, 37, -60, 400],
                    maximized: true,
                    minimized: false,
                })
            });
            core.server(event, Instant::now()).unwrap();
            resume.advance(core, false).unwrap();
            let effects = core.take_effects();
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::Input(_)))
            );
            effects.into_iter().find_map(|effect| match effect {
                Effect::Control(req) if matches!(req.command, Command::Attach { .. }) => {
                    Some(req.id)
                }
                _ => None,
            })
        };
        let desktop = |revision, state| ServerEvent::InputDesktopChanged { revision, state };
        assert!(deliver(&mut core, desktop(2, InputDesktopState::OtherDesktop)).is_none());
        assert!(deliver(&mut core, desktop(3, InputDesktopState::DefaultActive)).is_none());
        assert!(deliver(&mut core, ServerEvent::InputDesktopReady { revision: 3 }).is_none());
        let old_request = deliver(
            &mut core,
            ServerEvent::AttachmentRetired {
                attachment: original.id,
                reason: RetirementReason::Failure(Failure {
                    code: ErrorCode::SessionUnavailable,
                    message: "input desktop changed".into(),
                }),
                cleanup: CleanupResult::Complete,
            },
        )
        .expect("the source can now reopen");
        assert!(deliver(&mut core, desktop(4, InputDesktopState::OtherDesktop)).is_none());
        assert!(
            deliver(
                &mut core,
                ServerEvent::Error {
                    request_id: old_request,
                    attachment: None,
                    error: Failure {
                        code: ErrorCode::SessionUnavailable,
                        message: "unavailable".into()
                    }
                }
            )
            .is_none()
        );
        if source_closed {
            assert!(deliver(&mut core, ServerEvent::WindowClosed { window_id: 20 }).is_none());
        }
        assert!(deliver(&mut core, desktop(5, InputDesktopState::DefaultActive)).is_none());
        assert_eq!(
            deliver(&mut core, ServerEvent::InputDesktopReady { revision: 5 }).is_some(),
            !source_closed
        );
        assert_eq!(resume.is_reopening(original.target), !source_closed);
        let placement = resume.placement(original.target);
        assert_eq!(placement.is_some(), !source_closed);
        if let Some(position) = placement {
            assert_eq!(position.bounds, [-700, 37, -60, 400]);
            assert_eq!(position.frame, Some(frame));
            assert!(position.maximized && !position.minimized);
        }
    }
}

#[test]
fn four_window_resume_waits_for_the_selected_viewport_without_losing_parked_sources() {
    use crate::desktop_resume::DesktopResume;
    use anyremote_session::{InputDesktopState, RetirementReason, ViewInfo};

    let now = Instant::now();
    let mut core = tests::active();
    let mut resume = DesktopResume::default();
    let mut previous = Vec::new();
    for index in 0..4 {
        let mut window = crate::test_support::window(true, 1);
        window.window_id = 20 + index;
        core.update_window(&window);
        let attachment = Attachment {
            id: 10 + index,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: window.app_id,
                window_id: window.window_id,
            },
        };
        core.retained.insert(attachment.id, attachment.clone());
        previous.push(attachment);
    }
    core.attachment = previous.last().cloned();
    let mut deliver = |core: &mut ClientCore, event: ServerEvent| {
        resume.observe(core, &event, |_| None);
        core.server(event, now).unwrap();
    };
    deliver(
        &mut core,
        ServerEvent::InputDesktopChanged {
            revision: 2,
            state: InputDesktopState::OtherDesktop,
        },
    );
    for attachment in previous {
        deliver(
            &mut core,
            ServerEvent::AttachmentRetired {
                attachment: attachment.id,
                reason: RetirementReason::Failure(Failure {
                    code: ErrorCode::SessionUnavailable,
                    message: "input desktop changed".into(),
                }),
                cleanup: CleanupResult::Complete,
            },
        );
    }
    deliver(
        &mut core,
        ServerEvent::InputDesktopChanged {
            revision: 3,
            state: InputDesktopState::DefaultActive,
        },
    );
    deliver(&mut core, ServerEvent::InputDesktopReady { revision: 3 });
    core.take_effects();

    for (index, expected) in [23, 20, 21, 22].into_iter().enumerate() {
        if index == 1 {
            // First the HWND has only queued its viewport event, then its
            // request is on the wire. Neither step may consume a saved view.
            for _ in 0..2 {
                resume.advance(&mut core, true).unwrap();
                assert!(core.take_effects().is_empty());
            }
        }
        resume.advance(&mut core, false).unwrap();
        let request = core
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Control(r)
                    if r.command
                        == (Command::Attach {
                            window_id: expected,
                        }) =>
                {
                    Some(r.id)
                }
                _ => None,
            })
            .expect("the next original source should open exactly once");
        let window = core
            .windows
            .iter()
            .find(|w| w.window_id == expected)
            .unwrap()
            .clone();
        let attachment = Attachment {
            id: 100 + index as u64,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: window.app_id,
                window_id: expected,
            },
        };
        core.server(
            ServerEvent::Attached {
                request_id: request,
                attachment,
                view: ViewInfo::Window(window),
                selected: index == 0,
            },
            now,
        )
        .unwrap();
        core.take_effects();
    }
    resume.advance(&mut core, false).unwrap();
    assert!(core.take_effects().is_empty());
    assert_eq!(core.retained.len(), 4);
    assert_eq!(core.attachment.as_ref().unwrap().id, 100);
}

#[test]
fn takeover_blocks_late_activation_and_reset_ack_and_clears_pending_gesture() {
    let mut core = tests::active();
    let now = Instant::now();
    core.activate(9, 1, now).unwrap();
    let activation = RequestId::new(core.wire).unwrap();
    core.take_effects();
    let mut local = allowed(1, 2);
    local.state = WindowsSessionState::Returning;
    changed(&mut core, local);
    core.server(
        ServerEvent::Activation {
            request_id: activation,
            attachment: 10,
            outcome: ActivationOutcome::Foreground,
            window: crate::test_support::window(true, 3),
        },
        now,
    )
    .unwrap();
    assert!(!core.input.arming());
    assert!(core.reset_input(10, now).is_err());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );

    changed(&mut core, allowed(2, 3));
    assert!(core.remote_allowed());
    assert!(!core.input.synchronized());
    let (request_id, sequence, epoch) = tests::reset(&mut core);
    let mut local = allowed(2, 4);
    local.state = WindowsSessionState::LocalOnly;
    changed(&mut core, local);
    core.server(
        ServerEvent::InputResult {
            request_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
                    synchronized: true,
                    pressed: vec![],
                },
                buttons: vec![],
            }),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(!core.input.synchronized());
    assert!(core.resume_after_cleanup.is_none());
}

#[test]
fn authority_is_confirmed_on_reconnect_and_old_generation_never_reclaims() {
    let mut core = tests::active();
    let mut local = allowed(1, 2);
    local.state = WindowsSessionState::LocalOnly;
    changed(&mut core, local.clone());
    changed(&mut core, allowed(1, 1));
    changed(&mut core, allowed(1, 3));
    assert_eq!(core.windows_session(), Some(&local));
    assert!(!core.remote_allowed());
    core.on_disconnected("test").unwrap();
    core.connection = Connection::Connected;
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(2, 4));
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopChanged {
            revision: 1,
            state: anyremote_session::InputDesktopState::DefaultActive,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopReady { revision: 2 },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopReady { revision: 1 },
        Instant::now(),
    )
    .unwrap();
    assert!(core.remote_allowed());
    assert!(!core.input.synchronized());
    assert!(!core.input.arming());

    core.on_disconnected("test").unwrap();
    core.connection = Connection::Connected;
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(2, 4));
    core.server(
        ServerEvent::InputDesktopChanged {
            revision: 1,
            state: anyremote_session::InputDesktopState::DefaultActive,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    core.server(
        ServerEvent::InputDesktopReady { revision: 1 },
        Instant::now(),
    )
    .unwrap();
    assert!(core.remote_allowed());
}

#[test]
fn pending_return_immediately_blocks_input_and_old_status_cannot_reenable_it() {
    let mut core = tests::active();
    core.return_local(7, 1, Instant::now()).unwrap();
    let request_id = RequestId::new(core.wire).unwrap();
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(1, 1));
    assert!(!core.remote_allowed());
    assert!(core.activate(8, 1, Instant::now()).is_err());
    let mut status = allowed(1, 2);
    status.state = WindowsSessionState::Returning;
    core.server(
        ServerEvent::LocalReturnRequested { request_id, status },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    assert!(!core.input.arming());
}

#[test]
fn last_window_closed_does_not_remove_the_running_app() {
    let mut core = tests::active();
    let app = AppInfo {
        app_id: 1,
        launcher_id: Some("fixture".into()),
        label: "Fixture".into(),
        process_id: Some(123),
        state: AppState::Running,
    };
    core.server(ServerEvent::AppChanged { app: app.clone() }, Instant::now())
        .unwrap();
    core.server(ServerEvent::AppClosed { app_id: 1 }, Instant::now())
        .unwrap();
    assert_eq!(core.apps, [app]);
    assert!(core.windows.is_empty());
    core.server(
        ServerEvent::AppExited {
            app_id: 1,
            exit_code: Some(0),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.apps.is_empty());
}

#[test]
fn unknown_session_cannot_launch_attach_or_send_input() {
    let mut core = ClientCore::new(None);
    core.connection = Connection::Connected;
    let now = Instant::now();
    assert!(
        core.control(
            1,
            Command::LaunchApp {
                workspace: None,
                launcher_id: "fixture".into()
            },
            now
        )
        .is_err()
    );
    assert!(core.select(2, Some(20), now).is_err());
    assert!(core.reset_input(3, now).is_err());
    core.control(4, Command::ListApps, now).unwrap();
    core.control(5, Command::WindowsSessionStatus, now).unwrap();
    assert_eq!(core.pending_count(), 2);
}
