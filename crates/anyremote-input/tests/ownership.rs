//! Public API regression tests for reset barriers and input ownership.
use anyremote_input::{
    Acknowledgment, Button, ButtonBackend, Buttons, Error, KeyIdentity, Keyboard, KeyboardEvent,
    KeyboardState, RawKey,
};

fn raw(down: bool) -> RawKey {
    RawKey {
        key: KeyIdentity {
            virtual_key: 0x41,
            scan_code: 0x1e,
            extended: false,
        },
        down,
        repeat: false,
        repeat_count: 1,
        system: false,
    }
}
fn connect(k: &mut Keyboard) -> u64 {
    let reset = k.reset().unwrap();
    let KeyboardEvent::KeyboardReset { epoch } = reset else {
        unreachable!()
    };
    let batch = k.prepare(&[reset]).unwrap();
    k.acknowledge(
        batch.sequence(),
        &KeyboardState {
            epoch,
            synchronized: true,
            pressed: vec![],
        },
    )
    .unwrap();
    epoch
}

#[test]
fn ordered_batches_acknowledge_sent_state_not_newer_local_key_up() {
    let mut k = Keyboard::new();
    let epoch = connect(&mut k);
    let down = k.observe(raw(true), true).unwrap().unwrap();
    let sent = k.prepare(&[down]).unwrap();
    let up = k.observe(raw(false), true).unwrap().unwrap();
    assert!(matches!(
        k.prepare(std::slice::from_ref(&up)),
        Err(Error::InFlight)
    ));
    assert_eq!(
        k.acknowledge(
            sent.sequence(),
            &KeyboardState {
                epoch,
                synchronized: true,
                pressed: vec![raw(true).key]
            }
        )
        .unwrap(),
        Acknowledgment::Applied
    );
    let sent = k.prepare(&[up]).unwrap();
    k.acknowledge(
        sent.sequence(),
        &KeyboardState {
            epoch,
            synchronized: true,
            pressed: vec![],
        },
    )
    .unwrap();
}

#[test]
fn failed_ack_requires_reset_and_old_reply_cannot_unlock_new_epoch() {
    let mut k = Keyboard::new();
    let epoch = connect(&mut k);
    let down = k.observe(raw(true), true).unwrap().unwrap();
    let old = k.prepare(&[down]).unwrap();
    assert_eq!(
        k.acknowledge(
            old.sequence(),
            &KeyboardState {
                epoch,
                synchronized: true,
                pressed: vec![]
            }
        ),
        Err(Error::InvalidTransition)
    );
    assert!(!k.is_synchronized());
    // A delayed "correct" reply to a failed batch cannot undo the reset requirement.
    assert_eq!(
        k.acknowledge(
            old.sequence(),
            &KeyboardState {
                epoch,
                synchronized: true,
                pressed: vec![raw(true).key],
            }
        )
        .unwrap(),
        Acknowledgment::Stale
    );
    assert!(!k.is_synchronized());
    assert!(matches!(
        k.prepare(&[KeyboardEvent::KeyboardReset { epoch }]),
        Err(Error::ResetRequired)
    ));
    let reset = k.reset().unwrap();
    let new = k.prepare(&[reset]).unwrap();
    assert_eq!(
        k.acknowledge(
            old.sequence(),
            &KeyboardState {
                epoch,
                synchronized: true,
                pressed: vec![raw(true).key]
            }
        )
        .unwrap(),
        Acknowledgment::Stale
    );
    assert!(!k.is_synchronized());
    k.acknowledge(
        new.sequence(),
        &KeyboardState {
            epoch: epoch + 1,
            synchronized: true,
            pressed: vec![],
        },
    )
    .unwrap();
    let mut repeat = raw(true);
    repeat.repeat = true;
    assert!(k.observe(repeat, true).unwrap().is_none());
    k.observe(raw(false), true).unwrap();
    assert!(k.observe(raw(true), true).unwrap().is_some());
}

#[test]
fn duplicate_batch_transition_and_malformed_key_up_do_not_change_ownership() {
    let mut k = Keyboard::new();
    let epoch = connect(&mut k);
    let down = k.observe(raw(true), true).unwrap().unwrap();
    assert!(matches!(
        k.prepare(&[down.clone(), down.clone()]),
        Err(Error::InvalidTransition)
    ));
    let sent = k.prepare(&[down]).unwrap();
    k.acknowledge(
        sent.sequence(),
        &KeyboardState {
            epoch,
            synchronized: true,
            pressed: vec![raw(true).key],
        },
    )
    .unwrap();
    let mut bad = raw(false);
    bad.repeat_count = 2;
    assert!(k.observe(bad, true).is_err());
    let up = k
        .observe(raw(false), true)
        .unwrap()
        .expect("valid UP still owned");
    assert!(k.prepare(&[up]).is_ok());
}

#[test]
fn char_messages_are_never_reinterpreted_as_key_transitions() {
    assert!(RawKey::from_win32_message(0x102, 0x41, 1).is_err());
    assert_eq!(
        RawKey::from_win32_message(0x104, 0x11, 1 | (0x1d << 16) | (1 << 24))
            .unwrap()
            .key
            .virtual_key,
        0xa3
    );
}

#[test]
fn full_win32_repeat_count_is_preserved_with_one_owned_key() {
    let mut k = Keyboard::new();
    let epoch = connect(&mut k);
    let down = k.observe(raw(true), true).unwrap().unwrap();
    let repeated =
        RawKey::from_win32_message(0x100, 0x41, 0xffff | (0x1e << 16) | (1 << 30)).unwrap();
    assert_eq!(repeated.repeat_count, u16::MAX);
    let repeat = k.observe(repeated, true).unwrap().unwrap();
    let sent = k.prepare(&[down, repeat]).unwrap();
    assert_eq!(
        k.acknowledge(
            sent.sequence(),
            &KeyboardState {
                epoch,
                synchronized: true,
                pressed: vec![raw(true).key],
            }
        )
        .unwrap(),
        Acknowledgment::Applied
    );
}

#[test]
fn failed_pointer_release_keeps_ownership_and_other_releases_still_run() {
    #[derive(Default)]
    struct Fake {
        fail: bool,
        events: Vec<(Button, bool)>,
    }
    impl ButtonBackend for Fake {
        type Error = ();
        fn insert(&mut self, b: Button, d: bool) -> Result<(), ()> {
            self.events.push((b, d));
            if self.fail && !d && b == Button::Left {
                Err(())
            } else {
                Ok(())
            }
        }
    }
    let mut backend = Fake::default();
    let mut buttons = Buttons::default();
    buttons.set(Button::Left, true, &mut backend).unwrap();
    buttons.set(Button::Right, true, &mut backend).unwrap();
    backend.fail = true;
    assert!(buttons.release_all(&mut backend).is_err());
    assert!(buttons.contains(Button::Left));
    assert!(!buttons.contains(Button::Right));
    assert!(!backend.events.contains(&(Button::Middle, false)));
    backend.fail = false;
    buttons.release_all(&mut backend).unwrap();
    assert!(buttons.is_empty());
}
