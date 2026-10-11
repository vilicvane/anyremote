use anyremote_thumbbar_probe::progress::{Progress, State};

#[test]
fn value_starts_determinate_progress_but_preserves_blocking_states() {
    let mut p = Progress::before_first_publication();
    for state in [0, 1, 2, 4, 8] {
        p.set_state(state, true);
        p.set_value(37, 100, true);
        assert_eq!(
            p.state,
            Some(match state {
                4 => State::Error,
                8 => State::Paused,
                _ => State::Normal,
            })
        );
        assert!(p.display_known());
    }
    p.set_value(100, 100, true);
    assert_ne!(p.state, Some(State::None));
    p.set_state(0, true);
    assert_eq!(p.state, Some(State::None));
    assert!(p.value.is_none());
}

#[test]
fn late_value_does_not_prove_normal_and_a_later_explicit_state_can_complete_it() {
    let mut p = Progress::default();
    p.set_value(37, 100, true);
    assert_eq!(p.state, None);
    assert!(!p.display_known());
    p.set_state(8, true);
    assert_eq!(p.state, Some(State::Paused));
    assert!(p.display_known());
    p.set_state(1, true);
    assert!(p.value.is_none());
    assert!(p.display_known());
    p.set_state(4, true);
    assert!(!p.display_known());
}

#[test]
fn failure_and_u64_snapshot_roundtrip_do_not_lose_information() {
    let mut p = Progress::before_first_publication();
    p.set_value(u64::MAX - 1, u64::MAX, true);
    let saved = p.clone();
    p.set_state(0, false);
    p.set_value(0, 0, false);
    assert_eq!(p, saved);
    let json = serde_json::to_string(&p).unwrap();
    assert!(json.contains("\"18446744073709551615\""));
    assert_eq!(serde_json::from_str::<Progress>(&json).unwrap(), saved);
    p.set_value(0, 0, true);
    assert!(!p.display_known());
}
