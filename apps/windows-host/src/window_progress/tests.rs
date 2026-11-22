use super::*;

fn words(state: u32, value: Option<Value>) -> [u32; 8] {
    [
        MAGIC,
        2,
        state,
        u32::from(value.is_some()),
        value.map_or(0, |value| value.completed as u32),
        value.map_or(0, |value| (value.completed >> 32) as u32),
        value.map_or(0, |value| value.total as u32),
        value.map_or(0, |value| (value.total >> 32) as u32),
    ]
}

#[test]
fn exact_states_and_full_u64_values_survive_scalar_transport() {
    for state in [
        State::NoProgress,
        State::Indeterminate,
        State::Normal,
        State::Paused,
        State::Error,
    ] {
        let value = (!matches!(state, State::NoProgress | State::Indeterminate)).then_some(Value {
            completed: u64::MAX - 1,
            total: u64::MAX,
        });
        let raw = words(state.flag(), value);
        assert_eq!(
            read_fields(|field| Some(raw[field as usize])),
            Some(Snapshot { state, value })
        );
    }
}

#[test]
fn unavailable_is_not_no_progress_or_zero_percent() {
    assert_eq!(read_fields(|_| Some(0)), None);
    assert_eq!(read_fields(|_| None), None);
    let raw = words(UNAVAILABLE, None);
    assert_eq!(read_fields(|field| Some(raw[field as usize])), None);
    let raw = words(State::NoProgress.flag(), None);
    assert_eq!(
        read_fields(|field| Some(raw[field as usize])),
        Some(Snapshot {
            state: State::NoProgress,
            value: None
        })
    );
}

#[test]
fn native_arguments_are_not_clamped_or_interpreted_as_completion() {
    for value in [
        Value {
            completed: 0,
            total: 0,
        },
        Value {
            completed: 101,
            total: 100,
        },
        Value {
            completed: 100,
            total: 100,
        },
    ] {
        let raw = words(State::Normal.flag(), Some(value));
        assert_eq!(
            read_fields(|field| Some(raw[field as usize])),
            Some(Snapshot {
                state: State::Normal,
                value: Some(value)
            })
        );
    }
}

#[test]
fn every_interrupted_or_torn_field_read_returns_unavailable_without_retry() {
    let raw = words(
        State::Paused.flag(),
        Some(Value {
            completed: 37,
            total: 100,
        }),
    );
    for interrupted in 0..9 {
        let mut calls = 0;
        assert_eq!(
            read_fields(|field| {
                let index = calls;
                calls += 1;
                (index != interrupted).then_some(raw[field as usize])
            }),
            None
        );
        assert_eq!(calls, interrupted + 1);
    }
    for after in [0, 1, 3, 4, u32::MAX] {
        let mut revisions = 0;
        assert_eq!(
            read_fields(|field| {
                if matches!(field, Field::Revision) {
                    revisions += 1;
                    if revisions == 2 {
                        return Some(after);
                    }
                }
                Some(raw[field as usize])
            }),
            None
        );
        assert_eq!(revisions, 2);
    }
}

#[test]
fn odd_empty_unknown_combined_and_inconsistent_replies_are_rejected() {
    for field in 0..4 {
        let mut raw = words(State::Normal.flag(), None);
        raw[field] = [0, 3, 6, 2][field];
        assert_eq!(read_fields(|field| Some(raw[field as usize])), None);
    }
    for state in [State::NoProgress, State::Indeterminate] {
        let raw = words(
            state.flag(),
            Some(Value {
                completed: 75,
                total: 100,
            }),
        );
        assert_eq!(read_fields(|field| Some(raw[field as usize])), None);
    }
}

#[path = "tests/native.rs"]
mod native;
