use super::*;

#[test]
fn activity_event_is_scoped_to_run_and_authorization_generation() {
    let mut config = AgentConfig {
        run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
        generation: 17,
        session: SessionIdentity {
            session_id: 1,
            user_sid: "S-1-5-21-1".into(),
            authentication_id: 42,
            logon_time_100ns: 700,
        },
        controller_pid: 80,
        controller_created_100ns: 1000,
        input_backend: InputBackend::MediumOnly,
        remote_display: None,
    };
    let original = config.input_activity_event_name();
    assert_eq!(
        original,
        "Global\\AnyRemote.Session.142e5db4-e2bf-4ef4-91a8-7ff1e6335603.17.InputActivity"
    );
    config.generation += 1;
    assert_ne!(original, config.input_activity_event_name());
    config.generation -= 1;
    config.run_id.replace_range(..1, "2");
    assert_ne!(original, config.input_activity_event_name());
    assert_ne!(
        config.input_activity_event_name(),
        config.event_name(AgentSignal::Ready)
    );
    assert_eq!(
        config.webauthn_pipe_name(),
        r"\\.\pipe\AnyRemote.WebAuthn.1.242e5db4-e2bf-4ef4-91a8-7ff1e6335603"
    );
}

#[test]
fn input_scope_is_required_and_high_paths_are_explicit() {
    let config = AgentConfig {
        run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
        generation: 1,
        session: SessionIdentity {
            session_id: 1,
            user_sid: "S-1-5-21-1".into(),
            authentication_id: 42,
            logon_time_100ns: 700,
        },
        controller_pid: 80,
        controller_created_100ns: 1000,
        input_backend: InputBackend::MediumOnly,
        remote_display: None,
    };
    config.validate().unwrap();
    let mut missing_display = serde_json::to_value(&config).unwrap();
    missing_display
        .as_object_mut()
        .unwrap()
        .remove("remote_display");
    let preserved: AgentConfig = serde_json::from_value(missing_display).unwrap();
    assert!(preserved.remote_display.is_none());
    let mut assigned = config.clone();
    assigned.remote_display = Some(RemoteDisplayAssignment::SingleMonitor);
    let assigned: AgentConfig =
        serde_json::from_value(serde_json::to_value(assigned).unwrap()).unwrap();
    assert_eq!(
        assigned.remote_display,
        Some(RemoteDisplayAssignment::SingleMonitor)
    );
    let mut json = serde_json::to_value(&config).unwrap();
    json.as_object_mut().unwrap().remove("input_backend");
    assert!(serde_json::from_value::<AgentConfig>(json).is_err());
    let mut high = config.clone();
    high.input_backend = InputBackend::DesktopHigh {
        installed_broker: "relative.exe".into(),
    };
    assert!(high.validate().is_err());
    high.input_backend = InputBackend::DesktopHigh {
        installed_broker: std::env::current_dir().unwrap().join("installed.exe"),
    };
    high.validate().unwrap();
    assert_ne!(
        high.event_name(AgentSignal::Activate),
        high.event_name(AgentSignal::InputPrepared)
    );
    assert_ne!(
        high.installation_ready_event_name(),
        high.event_name(AgentSignal::Activate)
    );
    let invalid =
        serde_json::json!({"DesktopHigh":{"installed_broker":"relative.exe","fallback":true}});
    assert!(serde_json::from_value::<InputBackend>(invalid).is_err());
}
