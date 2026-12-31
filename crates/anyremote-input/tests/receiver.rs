//! Receiver ownership with deterministic injection failures and no OS input.
use anyremote_input::{
    Acknowledgment, Error, KeyIdentity, Keyboard, KeyboardBackend, KeyboardEvent, KeyboardReceiver,
    RawKey, ReceiveFailure,
};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

struct NativeState {
    target: bool,
    releases: bool,
    mapped: Option<u16>,
    external: Vec<u16>,
    calls: Vec<(KeyIdentity, bool, u16)>,
    mask_events: Vec<usize>,
    results: VecDeque<Result<u16, &'static str>>,
    invalidate_after: Option<usize>,
    checked_ownership: Vec<Vec<KeyIdentity>>,
}

struct Backend(Rc<RefCell<NativeState>>);

impl KeyboardBackend for Backend {
    type Error = &'static str;

    fn ensure_target(&self, owned: &[KeyIdentity]) -> Result<(), Self::Error> {
        let mut native = self.0.borrow_mut();
        native.checked_ownership.push(owned.to_vec());
        native.target.then_some(()).ok_or("target changed")
    }

    fn ensure_release(&self) -> Result<(), Self::Error> {
        self.0
            .borrow()
            .releases
            .then_some(())
            .ok_or("desktop unavailable")
    }

    fn key_code(&self, key: KeyIdentity) -> Result<u16, Self::Error> {
        Ok(self.0.borrow().mapped.unwrap_or(key.virtual_key))
    }

    fn is_down(&self, key_code: u16) -> Result<bool, Self::Error> {
        Ok(self.0.borrow().external.contains(&key_code))
    }

    fn insert(&mut self, key: KeyIdentity, down: bool, count: u16) -> Result<u16, Self::Error> {
        let mut state = self.0.borrow_mut();
        state.calls.push((key, down, count));
        if state.invalidate_after == Some(state.calls.len()) {
            state.target = false;
        }
        state.results.pop_front().unwrap_or(Ok(count))
    }

    fn mask_modifier_release(&mut self) -> Result<(), Self::Error> {
        let mut state = self.0.borrow_mut();
        let pos = state.calls.len();
        state.mask_events.push(pos);
        Ok(())
    }
}

fn receiver() -> (KeyboardReceiver<Backend>, Rc<RefCell<NativeState>>) {
    let native = Rc::new(RefCell::new(NativeState {
        target: true,
        releases: true,
        mapped: None,
        external: vec![],
        calls: vec![],
        mask_events: vec![],
        results: VecDeque::new(),
        invalidate_after: None,
        checked_ownership: vec![],
    }));
    (KeyboardReceiver::new(Backend(native.clone())), native)
}

fn key(vk: u16) -> KeyIdentity {
    KeyIdentity {
        virtual_key: vk,
        scan_code: vk - 0x40,
        extended: false,
    }
}

fn event(epoch: u64, vk: u16, down: bool) -> KeyboardEvent {
    KeyboardEvent::KeyEvent {
        epoch,
        key: key(vk),
        down,
        repeat: false,
        repeat_count: 1,
        system: false,
    }
}

fn reset<B: KeyboardBackend<Error = &'static str>>(
    receiver: &mut KeyboardReceiver<B>,
    sequence: u64,
    epoch: u64,
) {
    let state = receiver
        .apply(sequence, &[KeyboardEvent::KeyboardReset { epoch }])
        .unwrap();
    assert!(state.synchronized);
    assert!(state.pressed.is_empty());
}

/// A desktop grant permits owned UPs after the DOWN changes the foreground.
struct DesktopBackend(Backend);

impl KeyboardBackend for DesktopBackend {
    type Error = &'static str;

    fn ensure_target(&self, owned: &[KeyIdentity]) -> Result<(), Self::Error> {
        self.0.ensure_target(owned)
    }

    fn ensure_owned_up(&self, _owned: &[KeyIdentity]) -> Result<(), Self::Error> {
        self.ensure_release()
    }

    fn ensure_release(&self) -> Result<(), Self::Error> {
        self.0.ensure_release()
    }

    fn key_code(&self, key: KeyIdentity) -> Result<u16, Self::Error> {
        self.0.key_code(key)
    }

    fn is_down(&self, code: u16) -> Result<bool, Self::Error> {
        self.0.is_down(code)
    }

    fn insert(&mut self, key: KeyIdentity, down: bool, count: u16) -> Result<u16, Self::Error> {
        self.0.insert(key, down, count)
    }
}

#[test]
fn desktop_owned_up_survives_target_change_but_cannot_admit_a_new_down() {
    let (_, native) = receiver();
    let mut receiver = KeyboardReceiver::new(DesktopBackend(Backend(native.clone())));
    reset(&mut receiver, 1, 1);
    native.borrow_mut().invalidate_after = Some(1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    assert!(!native.borrow().target);

    let state = receiver.apply(3, &[event(1, 0x41, false)]).unwrap();
    assert!(state.synchronized);
    assert!(state.pressed.is_empty());
    let error = receiver.apply(4, &[event(1, 0x42, true)]).unwrap_err();
    assert_eq!(error.cause, ReceiveFailure::Backend("target changed"));
    assert_eq!(
        native.borrow().calls,
        [(key(0x41), true, 1), (key(0x41), false, 1)]
    );
    assert!(!receiver.state().synchronized);
}

#[test]
fn desktop_owned_up_retains_ownership_when_original_context_is_unavailable() {
    let (_, native) = receiver();
    let mut receiver = KeyboardReceiver::new(DesktopBackend(Backend(native.clone())));
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    native.borrow_mut().releases = false;
    let error = receiver.apply(3, &[event(1, 0x41, false)]).unwrap_err();
    assert_eq!(error.cause, ReceiveFailure::Backend("desktop unavailable"));
    assert_eq!(
        error.cleanup,
        Some(ReceiveFailure::Backend("desktop unavailable"))
    );
    assert_eq!(receiver.state().pressed, [key(0x41)]);
    assert!(!receiver.state().synchronized);
    assert_eq!(native.borrow().calls, [(key(0x41), true, 1)]);

    native.borrow_mut().releases = true;
    receiver.release_all().unwrap();
    assert!(receiver.state().pressed.is_empty());
}

#[test]
fn default_owned_up_still_requires_the_fixed_target() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    native.borrow_mut().target = false;
    let error = receiver.apply(3, &[event(1, 0x41, false)]).unwrap_err();
    assert_eq!(error.cause, ReceiveFailure::Backend("target changed"));
    assert!(error.cleanup.is_none());
    assert!(receiver.state().pressed.is_empty());
    assert!(!receiver.state().synchronized);
}

#[test]
fn sender_receiver_acknowledges_the_sent_batch_while_later_input_is_queued() {
    let (mut receiver, native) = receiver();
    let mut sender = Keyboard::new();
    let reset = sender.reset().unwrap();
    let batch = sender.prepare(&[reset]).unwrap();
    let state = receiver.apply(batch.sequence(), batch.events()).unwrap();
    assert_eq!(
        sender.acknowledge(batch.sequence(), &state).unwrap(),
        Acknowledgment::Applied
    );

    let raw = RawKey {
        key: key(0x41),
        down: true,
        repeat: false,
        repeat_count: 1,
        system: false,
    };
    let down = sender.observe(raw, true).unwrap().unwrap();
    let batch = sender.prepare(&[down]).unwrap();
    let up = sender
        .observe(RawKey { down: false, ..raw }, true)
        .unwrap()
        .unwrap();
    let state = receiver.apply(batch.sequence(), batch.events()).unwrap();
    assert_eq!(state.pressed, [raw.key]);
    sender.acknowledge(batch.sequence(), &state).unwrap();

    let batch = sender.prepare(&[up]).unwrap();
    let state = receiver.apply(batch.sequence(), batch.events()).unwrap();
    sender.acknowledge(batch.sequence(), &state).unwrap();
    assert!(state.pressed.is_empty());
    assert_eq!(
        native.borrow().calls,
        [(raw.key, true, 1), (raw.key, false, 1)]
    );
}

#[test]
fn delayed_batches_never_release_a_new_epochs_keys_or_consume_its_sequence() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    reset(&mut receiver, 4, 2);
    receiver.apply(5, &[event(2, 0x42, true)]).unwrap();
    native.borrow_mut().calls.clear();

    for (sequence, events) in [
        (2, vec![event(1, 0x41, true)]),
        (6, vec![event(1, 0x41, false)]),
        (7, vec![KeyboardEvent::KeyboardReset { epoch: 1 }]),
    ] {
        let error = receiver.apply(sequence, &events).unwrap_err();
        assert_eq!(error.cause, ReceiveFailure::StaleBatch);
        assert!(error.cleanup.is_none());
        assert_eq!(receiver.state().pressed, [key(0x42)]);
        assert!(receiver.state().synchronized);
    }
    assert!(native.borrow().calls.is_empty());
    receiver.apply(6, &[event(2, 0x42, false)]).unwrap();
}

#[test]
fn reset_can_skip_an_unsent_sender_batch_and_reconnection_starts_unsynchronized() {
    let (mut receiver, _) = receiver();
    let mut sender = Keyboard::new();
    let reset = sender.reset().unwrap();
    let sent = sender.prepare(&[reset]).unwrap();
    sender
        .acknowledge(
            sent.sequence(),
            &receiver.apply(sent.sequence(), sent.events()).unwrap(),
        )
        .unwrap();

    let raw = RawKey {
        key: key(0x41),
        down: true,
        repeat: false,
        repeat_count: 1,
        system: false,
    };
    let down = sender.observe(raw, true).unwrap().unwrap();
    let unsent = sender.prepare(&[down]).unwrap();
    let reset = sender.reset().unwrap();
    let sent = sender.prepare(&[reset]).unwrap();
    assert_eq!(sent.sequence(), unsent.sequence() + 1);
    let state = receiver.apply(sent.sequence(), sent.events()).unwrap();
    sender.acknowledge(sent.sequence(), &state).unwrap();
    receiver.release_all().unwrap();

    let (mut replacement, _) = self::receiver();
    assert!(!replacement.state().synchronized);
    let reset = sender.reset().unwrap();
    let sent = sender.prepare(&[reset]).unwrap();
    let state = replacement.apply(sent.sequence(), sent.events()).unwrap();
    sender.acknowledge(sent.sequence(), &state).unwrap();
}

#[test]
fn partial_down_owns_one_key_and_failed_cleanup_remains_visible_in_ack() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    native
        .borrow_mut()
        .results
        .extend([Ok(u16::MAX - 1), Err("release failed")]);
    let repeated = KeyboardEvent::KeyEvent {
        epoch: 1,
        key: key(0x41),
        down: true,
        repeat: false,
        repeat_count: u16::MAX,
        system: true,
    };
    let error = receiver.apply(2, &[repeated]).unwrap_err();
    assert_eq!(
        error.cause,
        ReceiveFailure::PartialInsertion {
            expected: u16::MAX,
            inserted: u16::MAX - 1
        }
    );
    assert_eq!(
        error.cleanup,
        Some(ReceiveFailure::Backend("release failed"))
    );
    assert_eq!(receiver.state().pressed, [key(0x41)]);
    assert!(!receiver.state().synchronized);
    assert_eq!(
        native.borrow().calls,
        [(key(0x41), true, u16::MAX), (key(0x41), false, 1)]
    );

    assert_eq!(
        receiver
            .apply(2, &[event(1, 0x41, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::StaleBatch
    );
    assert_eq!(native.borrow().calls.len(), 2);
    receiver.release_all().unwrap();
    assert!(receiver.state().pressed.is_empty());
    assert!(!receiver.state().synchronized);
}

#[test]
fn full_repeat_count_keeps_one_owned_key_and_first_down_identity() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    let remapped = KeyIdentity {
        virtual_key: 0x51,
        ..key(0x41)
    };
    native.borrow_mut().mapped = Some(0x51);
    let repeat = KeyboardEvent::KeyEvent {
        epoch: 1,
        key: remapped,
        down: true,
        repeat: true,
        repeat_count: u16::MAX,
        system: false,
    };
    assert_eq!(receiver.apply(3, &[repeat]).unwrap().pressed, [key(0x41)]);
    let up = KeyboardEvent::KeyEvent {
        epoch: 1,
        key: remapped,
        down: false,
        repeat: false,
        repeat_count: 1,
        system: false,
    };
    receiver.apply(4, &[up]).unwrap();
    assert_eq!(
        native.borrow().calls,
        [
            (key(0x41), true, 1),
            (key(0x41), true, u16::MAX),
            (key(0x41), false, 1),
        ]
    );
}

#[test]
fn reverse_cleanup_attempts_all_keys_and_retries_only_failed_releases() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver
        .apply(
            2,
            &[
                event(1, 0x41, true),
                event(1, 0x42, true),
                event(1, 0x43, true),
            ],
        )
        .unwrap();
    native.borrow_mut().calls.clear();
    native
        .borrow_mut()
        .results
        .extend([Err("C failed"), Ok(1), Err("A failed")]);
    assert_eq!(
        receiver.release_all(),
        Err(ReceiveFailure::Backend("C failed"))
    );
    assert_eq!(receiver.state().pressed, [key(0x41), key(0x43)]);
    assert_eq!(
        native.borrow().calls,
        [
            (key(0x43), false, 1),
            (key(0x42), false, 1),
            (key(0x41), false, 1)
        ]
    );
    native.borrow_mut().calls.clear();
    receiver.release_all().unwrap();
    assert_eq!(
        native.borrow().calls,
        [(key(0x43), false, 1), (key(0x41), false, 1)]
    );
}

#[test]
fn failed_reset_consumes_epoch_and_cannot_enable_a_same_epoch_retry() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    native.borrow_mut().releases = false;
    assert!(
        receiver
            .apply(3, &[KeyboardEvent::KeyboardReset { epoch: 2 }])
            .is_err()
    );
    assert_eq!(receiver.state().epoch, 2);
    assert!(!receiver.state().synchronized);
    assert_eq!(receiver.state().pressed, [key(0x41)]);

    native.borrow_mut().releases = true;
    assert_eq!(
        receiver
            .apply(4, &[KeyboardEvent::KeyboardReset { epoch: 2 }])
            .unwrap_err()
            .cause,
        ReceiveFailure::StaleBatch
    );
    assert_eq!(receiver.state().pressed, [key(0x41)]);
    reset(&mut receiver, 5, 3);
}

#[test]
fn target_loss_after_one_transition_releases_it_without_typing_the_next() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    native.borrow_mut().invalidate_after = Some(1);
    let error = receiver
        .apply(2, &[event(1, 0x41, true), event(1, 0x42, true)])
        .unwrap_err();
    assert_eq!(error.cause, ReceiveFailure::Backend("target changed"));
    assert!(error.cleanup.is_none());
    assert_eq!(
        native.borrow().calls,
        [(key(0x41), true, 1), (key(0x41), false, 1)]
    );
    assert_eq!(
        native.borrow().checked_ownership,
        [vec![], vec![], vec![key(0x41)]]
    );
    assert!(receiver.state().pressed.is_empty());
    assert!(!receiver.state().synchronized);

    assert!(
        receiver
            .apply(3, &[KeyboardEvent::KeyboardReset { epoch: 2 }])
            .is_err()
    );
    assert_eq!(receiver.state().epoch, 2);
    native.borrow_mut().target = true;
    reset(&mut receiver, 4, 3);
}

#[test]
fn eligibility_checks_receive_only_accepted_ownership_and_reset_receives_empty() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver
        .apply(
            2,
            &[
                event(1, 0x41, true),
                event(1, 0x42, true),
                event(1, 0x41, false),
                event(1, 0x42, false),
            ],
        )
        .unwrap();
    reset(&mut receiver, 3, 2);
    assert_eq!(
        native.borrow().checked_ownership,
        [
            vec![],
            vec![],
            vec![key(0x41)],
            vec![key(0x41), key(0x42)],
            vec![key(0x42)],
            vec![],
        ]
    );
}

#[test]
fn external_and_aliased_native_keys_cannot_be_acquired() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    native.borrow_mut().mapped = Some(0x51);
    native.borrow_mut().external.push(0x51);
    assert_eq!(
        receiver
            .apply(2, &[event(1, 0x41, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::KeyAlreadyHeld(0x51)
    );
    assert!(native.borrow().calls.is_empty());

    native.borrow_mut().external.clear();
    reset(&mut receiver, 3, 2);
    receiver.apply(4, &[event(2, 0x41, true)]).unwrap();
    assert_eq!(
        receiver
            .apply(5, &[event(2, 0x42, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::KeyAlreadyHeld(0x51)
    );
    assert_eq!(
        native.borrow().calls,
        [(key(0x41), true, 1), (key(0x41), false, 1)]
    );
}

#[test]
fn malformed_later_event_prevents_earlier_events_from_being_injected() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    let error = receiver
        .apply(2, &[event(1, 0x41, true), event(1, 0x42, false)])
        .unwrap_err();
    assert_eq!(
        error.cause,
        ReceiveFailure::InvalidEvent(Error::InvalidTransition)
    );
    assert!(native.borrow().calls.is_empty());
    assert!(!receiver.state().synchronized);
}

#[test]
fn missing_batch_invalidates_live_ownership_and_requires_a_new_reset() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    assert_eq!(
        receiver
            .apply(4, &[event(1, 0x42, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::OutOfOrder {
            expected: 3,
            received: 4
        }
    );
    assert_eq!(
        native.borrow().calls,
        [(key(0x41), true, 1), (key(0x41), false, 1)]
    );
    assert_eq!(
        receiver
            .apply(5, &[event(1, 0x42, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::ResetRequired
    );
    reset(&mut receiver, 7, 2);
}

#[test]
fn failed_up_and_cleanup_keep_the_key_until_a_confirmed_release() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[event(1, 0x41, true)]).unwrap();
    native.borrow_mut().results.extend([Ok(0), Ok(0)]);
    let error = receiver.apply(3, &[event(1, 0x41, false)]).unwrap_err();
    assert_eq!(
        error.cause,
        ReceiveFailure::PartialInsertion {
            expected: 1,
            inserted: 0
        }
    );
    assert_eq!(
        error.cleanup,
        Some(ReceiveFailure::PartialInsertion {
            expected: 1,
            inserted: 0
        })
    );
    assert_eq!(receiver.state().pressed, [key(0x41)]);
    receiver.release_all().unwrap();
    assert!(receiver.state().pressed.is_empty());
}

#[test]
fn backend_contract_violations_are_reported_without_forgetting_a_possible_down() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    native
        .borrow_mut()
        .results
        .extend([Ok(2), Err("release failed")]);
    assert_eq!(
        receiver
            .apply(2, &[event(1, 0x41, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::InvalidAcceptance {
            expected: 1,
            inserted: 2
        }
    );
    assert_eq!(receiver.state().pressed, [key(0x41)]);
    receiver.release_all().unwrap();
    reset(&mut receiver, 3, 2);
    native.borrow_mut().mapped = Some(0);
    assert_eq!(
        receiver
            .apply(4, &[event(2, 0x41, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::InvalidKeyCode(0)
    );
}

#[test]
fn sequence_exhaustion_never_wraps_into_replay_or_new_input() {
    let (mut receiver, native) = receiver();
    reset(&mut receiver, u64::MAX, 1);
    assert_eq!(
        receiver
            .apply(u64::MAX, &[event(1, 0x41, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::StaleBatch
    );
    assert_eq!(
        receiver
            .apply(0, &[event(1, 0x41, true)])
            .unwrap_err()
            .cause,
        ReceiveFailure::InvalidEvent(Error::InvalidTransition)
    );
    assert!(native.borrow().calls.is_empty());
}

#[test]
fn interrupted_release_masks_alt_and_win_once_without_affecting_normal_taps_or_other_keys() {
    let lalt = KeyIdentity {
        virtual_key: 0xA4,
        scan_code: 0x38,
        extended: false,
    };
    let lwin = KeyIdentity {
        virtual_key: 0x5B,
        scan_code: 0x5B,
        extended: true,
    };
    let lshift = KeyIdentity {
        virtual_key: 0xA0,
        scan_code: 0x2A,
        extended: false,
    };
    let ev = |epoch: u64, key: KeyIdentity, down: bool| KeyboardEvent::KeyEvent {
        epoch,
        key,
        down,
        repeat: false,
        repeat_count: 1,
        system: key.virtual_key == 0xA4,
    };

    // 1. Normal intentional Alt press & release via `apply` must NOT mask.
    let (mut receiver, native) = receiver();
    reset(&mut receiver, 1, 1);
    receiver.apply(2, &[ev(1, lalt, true)]).unwrap();
    receiver.apply(3, &[ev(1, lalt, false)]).unwrap();
    assert!(native.borrow().mask_events.is_empty());

    // 2. Interrupted release (`release_all`, e.g. Alt+Tab focus loss) with LAlt held
    //    must invoke `mask_modifier_release` ONCE immediately before the UP injection.
    native.borrow_mut().calls.clear();
    receiver.apply(4, &[ev(1, lalt, true)]).unwrap();
    receiver.release_all().unwrap();
    assert_eq!(native.borrow().calls, [(lalt, true, 1), (lalt, false, 1)]);
    assert_eq!(native.borrow().mask_events, [1]);

    // 3. Interrupted release with non-menu keys (Shift + A) must NOT mask.
    reset(&mut receiver, 5, 2);
    native.borrow_mut().calls.clear();
    native.borrow_mut().mask_events.clear();
    receiver
        .apply(6, &[ev(2, lshift, true), event(2, 0x41, true)])
        .unwrap();
    receiver.release_all().unwrap();
    assert!(native.borrow().mask_events.is_empty());

    // 4. Failed `ensure_release` defers masking until the retry succeeds, and
    //    holding both LAlt and LWin masks only once before both UPs.
    reset(&mut receiver, 7, 3);
    native.borrow_mut().calls.clear();
    native.borrow_mut().mask_events.clear();
    receiver
        .apply(8, &[ev(3, lalt, true), ev(3, lwin, true)])
        .unwrap();
    native.borrow_mut().releases = false;
    assert_eq!(
        receiver.release_all(),
        Err(ReceiveFailure::Backend("desktop unavailable"))
    );
    assert!(native.borrow().mask_events.is_empty());

    native.borrow_mut().releases = true;
    receiver.release_all().unwrap();
    assert_eq!(native.borrow().mask_events, [2]);
    assert_eq!(
        native.borrow().calls,
        [
            (lalt, true, 1),
            (lwin, true, 1),
            (lwin, false, 1),
            (lalt, false, 1),
        ]
    );
}
