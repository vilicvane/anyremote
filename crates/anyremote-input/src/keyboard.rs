use crate::{KeyIdentity, KeyboardEvent as InputEvent, KeyboardState};
use std::collections::{HashMap, HashSet};

pub fn key_tag(key: KeyIdentity) -> u32 {
    if key.scan_code == 0 {
        0x100_0000 | u32::from(key.virtual_key)
    } else {
        u32::from(key.scan_code) | (u32::from(key.extended) << 16)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// One observed Windows keyboard transition, preserving scan codes and repeat information.
pub struct RawKey {
    /// Original physical/virtual key identity.
    pub key: KeyIdentity,
    /// Press or repeat when true; release when false.
    pub down: bool,
    /// Event-time previous-down flag.
    pub repeat: bool,
    /// Original nonzero Win32 repeat count. Releases require one.
    pub repeat_count: u16,
    /// Whether this was a WM_SYSKEY message.
    pub system: bool,
}

impl RawKey {
    pub(crate) fn from_message(message: u32, virtual_key: u16, flags: isize) -> Self {
        let down = matches!(message, 0x100 | 0x104);
        let mut scan_code = ((flags as usize >> 16) & 0xff) as u16;
        // Right Shift (Set-1 0x36) is not an E0-prefixed key, yet Windows HID/RDP
        // stacks frequently set KF_EXTENDED (bit 24) on WM_KEYDOWN/WM_KEYUP.
        // Both MapVirtualKeyExW(0xE036, MAPVK_VSC_TO_VK_EX) and SendInput with
        // KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY reject/ignore 0x36.
        let extended = (flags as usize & (1 << 24) != 0) && scan_code != 0x36;
        let virtual_key = match virtual_key {
            0x10 => match scan_code {
                0x2a => 0xa0,
                0x36 => 0xa1,
                _ => virtual_key,
            },
            0x11 => {
                if extended {
                    0xa3
                } else {
                    0xa2
                }
            }
            0x12 => {
                if extended {
                    0xa5
                } else {
                    0xa4
                }
            }
            other => other,
        };
        // WM_KEY* has no full E1 prefix; Pause must use the explicit VK fallback.
        if virtual_key == 0x13 {
            scan_code = 0;
        }
        Self {
            key: KeyIdentity {
                virtual_key,
                scan_code,
                extended,
            },
            down,
            repeat: down && flags as usize & (1 << 30) != 0,
            repeat_count: flags as u16,
            system: matches!(message, 0x104 | 0x105),
        }
    }
    pub(crate) fn event(self, epoch: u64) -> InputEvent {
        InputEvent::KeyEvent {
            epoch,
            key: self.key,
            down: self.down,
            repeat: self.repeat,
            repeat_count: self.repeat_count,
            system: self.system,
        }
    }
}

pub struct Flight {
    pub epoch: u64,
    expected: HashMap<u32, KeyIdentity>,
}

#[derive(Default)]
pub struct Keyboard {
    pub epoch: u64,
    pub synchronized: bool,
    pub reset_pending: bool,
    desired: HashMap<u32, KeyIdentity>,
    confirmed: HashMap<u32, KeyIdentity>,
    physical: HashMap<u32, KeyIdentity>,
    blocked: HashSet<u32>,
    unobserved_held: HashSet<u16>,
}

impl Keyboard {
    pub fn reset(&mut self, _reason: &str) {
        self.epoch = self.epoch.checked_add(1).expect("keyboard epoch exhausted");
        self.synchronized = false;
        self.reset_pending = true;
        self.desired.clear();
        self.blocked.extend(self.physical.keys().copied());
    }
    #[cfg(test)]
    pub fn has_ownership(&self) -> bool {
        !self.desired.is_empty() || !self.confirmed.is_empty()
    }
    pub fn observe(
        &mut self,
        key: RawKey,
        remote: bool,
    ) -> Result<Option<InputEvent>, &'static str> {
        let tag = key_tag(key.key);
        if crate::validate_key_identity(key.key).is_err() {
            return Err("unsupported raw keyboard identity");
        }
        if (key.down && key.repeat_count == 0)
            || (!key.down && (key.repeat_count != 1 || key.repeat))
        {
            return Err("invalid keyboard repeat information");
        }
        if key.down {
            self.physical.entry(tag).or_insert(key.key);
            if !key.repeat {
                self.blocked.remove(&tag);
                self.unobserved_held.remove(&key.key.virtual_key);
            }
            // Do not reinterpret a fresh A as plain text while an old, reset
            // Ctrl is still physically held. Resume after those keys are released.
            if !remote
                || !self.synchronized
                || !self.blocked.is_empty()
                || !self.unobserved_held.is_empty()
            {
                self.blocked.insert(tag);
                return Ok(None);
            }
            if key.repeat && !self.desired.contains_key(&tag) {
                self.blocked.insert(tag);
                return Ok(None);
            }
            if !key.repeat && self.desired.contains_key(&tag) {
                return Err("duplicate keyboard down transition");
            }
            self.desired.entry(tag).or_insert(key.key);
            Ok(Some(key.event(self.epoch)))
        } else {
            self.physical.remove(&tag);
            self.blocked.remove(&tag);
            self.unobserved_held.remove(&key.key.virtual_key);
            if self.desired.remove(&tag).is_some() && remote && self.synchronized {
                Ok(Some(key.event(self.epoch)))
            } else {
                Ok(None)
            }
        }
    }
    pub fn checked_flight(&self, events: &[InputEvent]) -> Result<Flight, crate::Error> {
        let mut expected = self.confirmed.clone();
        for event in events {
            match event {
                InputEvent::KeyboardReset { .. } => expected.clear(),
                InputEvent::KeyEvent {
                    key, down, repeat, ..
                } => {
                    let tag = key_tag(*key);
                    if *down {
                        if expected.contains_key(&tag) != *repeat {
                            return Err(crate::Error::InvalidTransition);
                        }
                        expected.entry(tag).or_insert(*key);
                    } else if expected.remove(&tag).is_none() {
                        return Err(crate::Error::InvalidTransition);
                    }
                }
            }
        }
        Ok(Flight {
            epoch: self.epoch,
            expected,
        })
    }
    #[cfg(test)]
    pub fn flight(&self, events: &[InputEvent]) -> Flight {
        self.checked_flight(events).unwrap()
    }
    /// An older in-flight response cannot acknowledge or reopen a newer reset barrier.
    pub fn acknowledge(
        &mut self,
        flight: &Flight,
        state: &KeyboardState,
        accepted: bool,
    ) -> Result<(), &'static str> {
        if flight.epoch != self.epoch {
            return Ok(());
        }
        let actual: HashMap<_, _> = state
            .pressed
            .iter()
            .map(|key| (key_tag(*key), *key))
            .collect();
        if !accepted
            || !state.synchronized
            || state.epoch != flight.epoch
            || actual.len() != state.pressed.len()
            || actual.len() != flight.expected.len()
            || actual.keys().any(|key| !flight.expected.contains_key(key))
        {
            return Err("remote keyboard ownership acknowledgment differed from sent request");
        }
        self.confirmed = actual;
        self.synchronized = true;
        Ok(())
    }
    pub fn owns_key(&self, key: KeyIdentity) -> bool {
        self.desired.contains_key(&key_tag(key))
    }
    pub fn has_owned_keys(&self) -> bool {
        !self.desired.is_empty()
    }
    /// Release-only reconciliation for remotely owned keys whose physical UP was
    /// dropped by Windows or an IME (e.g., Windows dual-Shift `WM_KEYUP`
    /// suppression or a shell chord consuming a modifier's release). Never
    /// synthesizes a key-down transition.
    pub fn reconcile_released_owned(
        &mut self,
        remote: bool,
        mut is_down: impl FnMut(KeyIdentity) -> bool,
    ) -> Vec<InputEvent> {
        let mut released: Vec<(u32, KeyIdentity)> = self
            .desired
            .iter()
            .filter_map(|(&tag, &key)| (!is_down(key)).then_some((tag, key)))
            .collect();
        released.sort_by_key(|(tag, _)| *tag);
        let mut events = Vec::new();
        for (tag, key) in released {
            self.desired.remove(&tag);
            self.physical.remove(&tag);
            self.blocked.remove(&tag);
            self.unobserved_held.remove(&key.virtual_key);
            if remote && self.synchronized {
                events.push(InputEvent::KeyEvent {
                    epoch: self.epoch,
                    key,
                    down: false,
                    repeat: false,
                    repeat_count: 1,
                    system: false,
                });
            }
        }
        events
    }
    pub fn has_blockers(&self) -> bool {
        !self.blocked.is_empty() || !self.unobserved_held.is_empty()
    }
    pub fn blocker_counts(&self) -> (usize, usize) {
        (self.blocked.len(), self.unobserved_held.len())
    }
    /// Refocus can miss key-up messages delivered to another local window.
    /// This is release-only reconciliation: it never creates desired/remote DOWN.
    pub fn forget_released_blockers(&mut self, mut is_down: impl FnMut(KeyIdentity) -> bool) {
        self.unobserved_held.retain(|virtual_key| {
            is_down(KeyIdentity {
                virtual_key: *virtual_key,
                scan_code: 0,
                extended: false,
            })
        });
        let released: Vec<_> = self
            .blocked
            .iter()
            .copied()
            .filter(|tag| self.physical.get(tag).is_none_or(|key| !is_down(*key)))
            .collect();
        for tag in released {
            self.blocked.remove(&tag);
            self.physical.remove(&tag);
        }
    }
    pub fn block_unobserved_held(&mut self, keys: impl IntoIterator<Item = u16>) {
        for virtual_key in keys {
            // A VK snapshot cannot distinguish keypad/main Enter or reconstruct
            // a scan prefix. Keep unknown DOWNs separate from observed ownership.
            if !self
                .desired
                .values()
                .any(|key| key.virtual_key == virtual_key)
            {
                self.unobserved_held.insert(virtual_key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(down: bool, repeat: bool) -> RawKey {
        RawKey {
            key: KeyIdentity {
                virtual_key: 0x41,
                scan_code: 0x1e,
                extended: false,
            },
            down,
            repeat,
            repeat_count: 1,
            system: false,
        }
    }
    fn synchronized() -> Keyboard {
        let mut keyboard = Keyboard::default();
        keyboard.reset("connect");
        let flight = keyboard.flight(&[InputEvent::KeyboardReset { epoch: 1 }]);
        keyboard.reset_pending = false;
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        keyboard
    }
    #[test]
    fn acknowledgment_tracks_sent_snapshot_not_newer_queued_up() {
        let mut keyboard = synchronized();
        let down = keyboard.observe(key(true, false), true).unwrap().unwrap();
        let flight = keyboard.flight(&[down]);
        let up = keyboard.observe(key(false, false), true).unwrap().unwrap();
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![key(true, false).key],
                },
                true,
            )
            .unwrap();
        let flight = keyboard.flight(&[up]);
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(!keyboard.has_ownership());
    }
    #[test]
    fn reset_blocks_held_repeat_and_ignores_old_in_flight_ack() {
        let mut keyboard = synchronized();
        let down = keyboard.observe(key(true, false), true).unwrap().unwrap();
        let old = keyboard.flight(&[down]);
        keyboard.reset("lost focus");
        keyboard
            .acknowledge(
                &old,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![key(true, false).key],
                },
                true,
            )
            .unwrap();
        assert!(!keyboard.synchronized);
        let reset = keyboard.flight(&[InputEvent::KeyboardReset { epoch: 2 }]);
        keyboard
            .acknowledge(
                &reset,
                &KeyboardState {
                    epoch: 2,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(keyboard.observe(key(true, true), true).unwrap().is_none());
        assert!(keyboard.observe(key(false, false), true).unwrap().is_none());
        assert!(keyboard.observe(key(true, false), true).unwrap().is_some());
    }
    #[test]
    fn failed_reset_cannot_enable_input_and_new_down_during_barrier_is_not_rebuilt() {
        let mut keyboard = synchronized();
        keyboard.reset("overflow");
        assert!(keyboard.observe(key(true, false), true).unwrap().is_none());
        let flight = keyboard.flight(&[InputEvent::KeyboardReset { epoch: 2 }]);
        assert!(
            keyboard
                .acknowledge(
                    &flight,
                    &KeyboardState {
                        epoch: 2,
                        synchronized: false,
                        pressed: vec![key(true, false).key]
                    },
                    false
                )
                .is_err()
        );
        assert!(!keyboard.synchronized);
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 2,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(keyboard.observe(key(true, true), true).unwrap().is_none());
    }
    #[test]
    fn reset_modifier_cannot_turn_the_next_shortcut_into_plain_typing() {
        let mut keyboard = synchronized();
        let ctrl = RawKey {
            key: KeyIdentity {
                virtual_key: 0xa2,
                scan_code: 0x1d,
                extended: false,
            },
            ..key(true, false)
        };
        keyboard.observe(ctrl, true).unwrap();
        keyboard.reset("IME entered");
        let reset = keyboard.flight(&[InputEvent::KeyboardReset { epoch: 2 }]);
        keyboard
            .acknowledge(
                &reset,
                &KeyboardState {
                    epoch: 2,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(keyboard.observe(key(true, false), true).unwrap().is_none());
        assert!(
            keyboard
                .observe(
                    RawKey {
                        down: false,
                        ..ctrl
                    },
                    true
                )
                .unwrap()
                .is_none()
        );
        keyboard.observe(key(false, false), true).unwrap();
        assert!(keyboard.observe(key(true, false), true).unwrap().is_some());
    }
    #[test]
    fn refocus_can_forget_an_up_received_elsewhere_but_never_reconstructs_down() {
        let mut keyboard = synchronized();
        keyboard.observe(key(true, false), true).unwrap();
        keyboard.reset("lost focus");
        keyboard.forget_released_blockers(|_| true);
        assert_eq!(keyboard.blocked.len(), 1);
        assert!(keyboard.desired.is_empty());
        keyboard.forget_released_blockers(|_| false);
        assert!(keyboard.blocked.is_empty());
        let reset = keyboard.flight(&[InputEvent::KeyboardReset { epoch: 2 }]);
        keyboard
            .acknowledge(
                &reset,
                &KeyboardState {
                    epoch: 2,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(keyboard.observe(key(true, false), true).unwrap().is_some());
    }
    #[test]
    fn held_before_focus_is_only_a_blocker_never_an_injected_modifier() {
        let mut keyboard = synchronized();
        let ctrl = KeyIdentity {
            virtual_key: 0xa2,
            scan_code: 0x1d,
            extended: false,
        };
        keyboard.block_unobserved_held([ctrl.virtual_key]);
        assert!(!keyboard.has_ownership());
        assert!(keyboard.observe(key(true, false), true).unwrap().is_none());
        keyboard.forget_released_blockers(|_| false);
        assert!(keyboard.observe(key(true, false), true).unwrap().is_some());
    }
    #[test]
    fn unobserved_keypad_enter_up_clears_virtual_blocker_without_faking_a_scan() {
        let mut keyboard = synchronized();
        keyboard.block_unobserved_held([0x0d]);
        let up = RawKey::from_message(0x101, 0x0d, 1 | (0x1c << 16) | (1 << 24));
        assert!(keyboard.observe(up, true).unwrap().is_none());
        assert!(keyboard.unobserved_held.is_empty());
        assert!(keyboard.observe(key(true, false), true).unwrap().is_some());
    }
    #[test]
    fn repeats_keep_one_lease_and_virtual_key_changes_do_not_change_physical_identity() {
        let mut keyboard = synchronized();
        let first = keyboard.observe(key(true, false), true).unwrap().unwrap();
        let repeated = keyboard.observe(key(true, true), true).unwrap().unwrap();
        let flight = keyboard.flight(&[first, repeated]);
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![key(true, false).key],
                },
                true,
            )
            .unwrap();
        let mut up = key(false, false);
        up.key.virtual_key = 0x42;
        let event = keyboard.observe(up, true).unwrap().unwrap();
        let flight = keyboard.flight(&[event]);
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(!keyboard.has_ownership());
    }
    #[test]
    fn message_metadata_preserves_side_extended_repeat_count_and_system_origin() {
        let flags = 3 | (0x1d << 16) | (1 << 24) | (1 << 30);
        let raw = RawKey::from_message(0x104, 0x11, flags);
        assert_eq!(raw.key.virtual_key, 0xa3);
        assert_eq!(raw.key.scan_code, 0x1d);
        assert!(raw.key.extended);
        assert_eq!(raw.repeat_count, 3);
        assert!(raw.repeat);
        assert!(raw.system);
        assert_eq!(
            RawKey::from_message(0x100, 0x10, 1 | (0x36 << 16))
                .key
                .virtual_key,
            0xa1
        );
        // Surface/HID keyboards frequently set KF_EXTENDED (bit 24) on Right Shift.
        let rshift_ext_down = RawKey::from_message(0x100, 0x10, 1 | (0x36 << 16) | (1 << 24));
        let rshift_plain_up = RawKey::from_message(0x101, 0x10, (0xc0360001_u32) as isize);
        assert_eq!(rshift_ext_down.key.virtual_key, 0xa1);
        assert_eq!(rshift_ext_down.key.scan_code, 0x36);
        assert!(!rshift_ext_down.key.extended);
        assert_eq!(key_tag(rshift_ext_down.key), key_tag(rshift_plain_up.key));
        assert_eq!(
            RawKey::from_message(0x100, 0x13, 1 | (0x45 << 16))
                .key
                .scan_code,
            0
        );
        let up = RawKey::from_message(0x101, 0x41, (0xc01e0001_u32) as isize);
        assert!(!up.down);
        assert!(!up.repeat);
        assert_eq!(up.repeat_count, 1);
    }

    #[test]
    fn reconcile_released_clears_stale_unobserved_and_observed_blockers_while_keeping_held_modifier()
     {
        let mut keyboard = synchronized();
        let ctrl = RawKey {
            key: KeyIdentity {
                virtual_key: 0xa2,
                scan_code: 0x1d,
                extended: false,
            },
            ..key(true, false)
        };
        // Simulate a stale observed blocker (Ctrl pressed before reset) and a
        // stale unobserved blocker (Win held across focus whose UP was swallowed).
        keyboard.observe(ctrl, true).unwrap();
        keyboard.reset("focus_handoff");
        let reset = keyboard.flight(&[InputEvent::KeyboardReset { epoch: 2 }]);
        keyboard.reset_pending = false;
        keyboard
            .acknowledge(
                &reset,
                &KeyboardState {
                    epoch: 2,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        keyboard.block_unobserved_held([0x5b]);
        assert!(keyboard.has_blockers());
        assert_eq!(keyboard.blocker_counts(), (1, 1));

        // While Ctrl is genuinely held and Win was already released, reconciling
        // clears Win only and keeps Ctrl blocking fresh typing.
        keyboard.forget_released_blockers(|k| k.virtual_key == 0xa2);
        assert_eq!(keyboard.blocker_counts(), (1, 0));
        assert!(keyboard.observe(key(true, false), true).unwrap().is_none());

        // Once Ctrl is also physically released (missed UP), reconciliation clears
        // all blockers and Backspace/normal keys resume immediately.
        keyboard.forget_released_blockers(|_| false);
        assert!(!keyboard.has_blockers());
        assert_eq!(keyboard.blocker_counts(), (0, 0));
        let back = RawKey::from_message(0x100, 0x08, 1 | (0x0e << 16));
        assert!(keyboard.observe(back, true).unwrap().is_some());
    }

    #[test]
    fn reconcile_released_owned_releases_dropped_dual_shift_and_allows_fresh_down() {
        let mut keyboard = synchronized();
        let lshift = RawKey::from_message(0x100, 0x10, 1 | (0x2a << 16));
        let rshift = RawKey::from_message(0x100, 0x10, 1 | (0x36 << 16));
        let lshift_up = RawKey::from_message(0x101, 0x10, (0xc02a_0001_u32) as isize);

        let e1 = keyboard.observe(lshift, true).unwrap().unwrap();
        let e2 = keyboard.observe(rshift, true).unwrap().unwrap();
        let e3 = keyboard.observe(lshift_up, true).unwrap().unwrap();
        let flight = keyboard.flight(&[e1, e2, e3]);
        keyboard
            .acknowledge(
                &flight,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![rshift.key],
                },
                true,
            )
            .unwrap();
        assert!(keyboard.owns_key(rshift.key));
        assert!(!keyboard.owns_key(lshift.key));

        // Windows dropped RShift's WM_KEYUP while LShift was held. Reconciling
        // emits the matching release and clears ownership so a fresh RShift
        // press succeeds without a duplicate-down error.
        let releases = keyboard.reconcile_released_owned(true, |_| false);
        assert_eq!(releases.len(), 1);
        assert!(matches!(
            releases[0],
            InputEvent::KeyEvent {
                key,
                down: false,
                repeat: false,
                repeat_count: 1,
                ..
            } if key == rshift.key
        ));
        assert!(!keyboard.has_owned_keys());

        let fresh = keyboard.observe(rshift, true).unwrap().unwrap();
        let flight2 = keyboard.flight(&[releases[0].clone(), fresh]);
        keyboard
            .acknowledge(
                &flight2,
                &KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![rshift.key],
                },
                true,
            )
            .unwrap();
        assert!(keyboard.owns_key(rshift.key));
    }
}
