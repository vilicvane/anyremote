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
}
