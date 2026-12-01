use anyremote_session::*;

fn id() -> RequestId {
    RequestId::new(1).unwrap()
}
fn status() -> WindowsSessionInfo {
    WindowsSessionInfo {
        windows_session_id: 1,
        session_identity: "ab".repeat(32),
        generation: 1,
        revision: 1,
        state: WindowsSessionState::RemoteAllowed,
        reason: None,
        cleanup: CleanupResult::Complete,
    }
}

#[test]
fn launcher_commands_are_configured_ids_not_paths_or_command_lines() {
    for launcher_id in ["", "x y", "C:\\test.exe", "test/other", "bad\0id"] {
        assert!(
            ControlRequest {
                id: id(),
                command: Command::LaunchApp {
                    workspace: None,
                    launcher_id: launcher_id.into()
                }
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        ControlRequest {
            id: id(),
            command: Command::LaunchApp {
                workspace: None,
                launcher_id: "editor-1.local".into()
            }
        }
        .validate()
        .is_ok()
    );
    for command in [
        Command::CloseApp { app_id: 0 },
        Command::ReturnLocal {
            expected_revision: 0,
        },
    ] {
        assert!(ControlRequest { id: id(), command }.validate().is_err());
    }
}

#[test]
fn catalogs_reject_duplicates_and_oversize_payloads() {
    let launcher = LauncherInfo {
        id: "editor".into(),
        label: "Editor".into(),
    };
    assert!(
        ServerEvent::Launchers {
            request_id: id(),
            launchers: vec![launcher.clone(), launcher],
            launcher_icons: false,
            app_search: false,
            launch_by_path: false,
        }
        .validate()
        .is_err()
    );
    let app = AppInfo {
        app_id: 1,
        launcher_id: None,
        label: "external".into(),
        process_id: None,
        state: AppState::Running,
    };
    assert!(
        ServerEvent::Apps {
            request_id: id(),
            apps: vec![app.clone(), app]
        }
        .validate()
        .is_err()
    );
    let launchers = (0..65)
        .map(|n| LauncherInfo {
            id: format!("app-{n}"),
            label: "app".into(),
        })
        .collect();
    assert!(
        ServerEvent::Launchers {
            request_id: id(),
            launchers,
            launcher_icons: false,
            app_search: false,
            launch_by_path: false,
        }
        .validate()
        .is_err()
    );
}

#[test]
fn session_authority_requires_exact_identity_nonzero_version_and_proven_cleanup() {
    status().validate().unwrap();
    for field in 0..4 {
        let mut invalid = status();
        match field {
            0 => invalid.session_identity = "raw-user-sid".into(),
            1 => invalid.generation = 0,
            2 => invalid.revision = 0,
            _ => {
                invalid.cleanup = CleanupResult::Pending {
                    error: Failure {
                        code: ErrorCode::CleanupPending,
                        message: "native ownership remains".into(),
                    },
                }
            }
        }
        assert!(invalid.validate().is_err());
    }
}

#[test]
fn local_return_request_ack_is_not_a_resume_or_physical_return_claim() {
    assert!(
        ServerEvent::LocalReturnRequested {
            request_id: id(),
            status: status()
        }
        .validate()
        .is_err()
    );
    let mut returning = status();
    returning.state = WindowsSessionState::Returning;
    let event = ServerEvent::LocalReturnRequested {
        request_id: id(),
        status: returning,
    };
    event.validate().unwrap();
    assert_eq!(event.request_id(), Some(id()));
    assert_eq!(
        ServerEvent::AppExited {
            app_id: 1,
            exit_code: Some(0)
        }
        .request_id(),
        None
    );
}
