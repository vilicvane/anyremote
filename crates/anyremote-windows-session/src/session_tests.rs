use super::*;

fn entry(session_id: u32, state: WTS_CONNECTSTATE_CLASS) -> WTS_SESSION_INFOW {
    WTS_SESSION_INFOW {
        SessionId: session_id,
        State: state,
        ..Default::default()
    }
}

fn snapshot(session_id: u32, logon_time_100ns: i64) -> SessionSnapshot {
    SessionSnapshot {
        session_id,
        state: ConnectionState::Disconnected,
        lock: LockState::Locked,
        console_session_id: Some(3),
        logon_time_100ns,
        connect_time_100ns: 0,
        disconnect_time_100ns: 0,
        protocol: 0,
    }
}

#[test]
fn listener_and_service_do_not_obstruct_the_original_disconnected_logon() {
    let entries = [
        entry(0, WTSDisconnected),
        entry(1, WTSDisconnected),
        entry(3, WTSConnected),
        entry(65_536, WTSListen),
    ];
    let mut queried = Vec::new();
    let result = logon_snapshots(&entries, |id| {
        queried.push(id);
        match id {
            1 => Ok(snapshot(1, 134_372_326_880_310_654)),
            3 => Ok(snapshot(3, 0)),
            _ => panic!("service/listener is not a user-session candidate"),
        }
    })
    .unwrap();
    assert_eq!(queried, [1, 3]);
    assert_eq!(result, [snapshot(1, 134_372_326_880_310_654)]);
}

#[test]
fn only_explicit_listener_state_is_excluded_before_query() {
    let states = [
        WTSActive,
        WTSConnected,
        WTSConnectQuery,
        WTSShadow,
        WTSDisconnected,
        WTSIdle,
        WTSReset,
        WTSDown,
        WTSInit,
        WTS_CONNECTSTATE_CLASS(99),
    ];
    let entries: Vec<_> = states
        .iter()
        .enumerate()
        .map(|(index, &state)| entry(index as u32 + 1, state))
        .collect();
    let mut queried = Vec::new();
    let result = logon_snapshots(&entries, |id| {
        queried.push(id);
        Ok(snapshot(id, 10))
    })
    .unwrap();
    assert_eq!(queried, (1..=states.len() as u32).collect::<Vec<_>>());
    assert_eq!(result.len(), states.len());
}

#[test]
fn user_candidate_query_failure_never_returns_a_partial_directory() {
    let entries = [entry(1, WTSActive), entry(2, WTSDisconnected)];
    let mut queried = Vec::new();
    let result = logon_snapshots(&entries, |id| {
        queried.push(id);
        if id == 1 {
            Ok(snapshot(id, 10))
        } else {
            Err(Error::InvalidData("WTS returned another session"))
        }
    });
    assert_eq!(queried, [1, 2]);
    assert!(matches!(
        result,
        Err(Error::InvalidData("WTS returned another session"))
    ));
}
