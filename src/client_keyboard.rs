//! Keyboard ownership for the UI queue and one in-flight request.
//! Event-time flags come from WM_KEY*/WM_SYSKEY*, never asynchronous key state.
use crate::remote_wire::{InputEvent, KeyIdentity, KeyboardState};
use std::collections::{HashMap, HashSet};

pub fn key_tag(key: KeyIdentity) -> u32 {
    if key.scan_code == 0 {
        0x100_0000 | u32::from(key.virtual_key)
    } else {
        u32::from(key.scan_code) | (u32::from(key.extended) << 16)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawKey {
    pub key: KeyIdentity,
    pub down: bool,
    pub repeat: bool,
    pub repeat_count: u16,
    pub system: bool,
}

impl RawKey {
    pub fn from_message(message: u32, virtual_key: u16, flags: isize) -> Self {
        let down = matches!(message, 0x100 | 0x104);
        let mut scan_code = ((flags as usize >> 16) & 0xff) as u16;
        let extended = flags as usize & (1 << 24) != 0;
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
    pub fn event(self, epoch: u64) -> InputEvent {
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
    pub reason: String,
    desired: HashMap<u32, KeyIdentity>,
    confirmed: HashMap<u32, KeyIdentity>,
    physical: HashMap<u32, KeyIdentity>,
    blocked: HashSet<u32>,
    unobserved_held: HashSet<u16>,
    pub suppressed_remote_downs: u64,
}

impl Keyboard {
    pub fn reset(&mut self, reason: &str) {
        self.epoch = self.epoch.checked_add(1).expect("keyboard epoch exhausted");
        self.synchronized = false;
        self.reset_pending = true;
        self.desired.clear();
        self.blocked.extend(self.physical.keys().copied());
        self.reason = reason.into();
    }
    pub fn idle_for_diagnostic(&self) -> bool {
        self.synchronized
            && !self.reset_pending
            && self.desired.is_empty()
            && self.confirmed.is_empty()
            && self.physical.is_empty()
            && self.blocked.is_empty()
            && self.unobserved_held.is_empty()
    }
    pub fn has_ownership(&self) -> bool {
        !self.desired.is_empty() || !self.confirmed.is_empty()
    }
    pub fn observe(
        &mut self,
        key: RawKey,
        remote: bool,
    ) -> Result<Option<InputEvent>, &'static str> {
        let tag = key_tag(key.key);
        if remote && crate::remote_wire::validate_key_identity(key.key).is_err() {
            return Err("unsupported raw keyboard identity");
        }
        if key.down {
            self.physical.entry(tag).or_insert(key.key);
            if !key.repeat {
                self.blocked.remove(&tag);
                self.unobserved_held.remove(&key.key.virtual_key);
            }
            if !(1..=32).contains(&key.repeat_count) {
                return Err("keyboard repeat count outside bound");
            }
            // Do not reinterpret a fresh A as plain text while an old, reset
            // Ctrl is still physically held. Resume after those keys are released.
            if !remote
                || !self.synchronized
                || !self.blocked.is_empty()
                || !self.unobserved_held.is_empty()
            {
                self.blocked.insert(tag);
                self.suppressed_remote_downs += u64::from(remote);
                return Ok(None);
            }
            if key.repeat && !self.desired.contains_key(&tag) {
                self.blocked.insert(tag);
                self.suppressed_remote_downs += 1;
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
            if key.repeat_count != 1 || key.repeat {
                return Err("invalid keyboard up transition");
            }
            if self.desired.remove(&tag).is_some() && remote && self.synchronized {
                Ok(Some(key.event(self.epoch)))
            } else {
                Ok(None)
            }
        }
    }
    pub fn flight(&self, events: &[InputEvent]) -> Flight {
        let mut expected = self.confirmed.clone();
        for event in events {
            match event {
                InputEvent::KeyboardReset { .. } => expected.clear(),
                InputEvent::KeyEvent { key, down, .. } => {
                    let tag = key_tag(*key);
                    if *down {
                        expected.entry(tag).or_insert(*key);
                    } else {
                        expected.remove(&tag);
                    }
                }
                _ => {}
            }
        }
        Flight {
            epoch: self.epoch,
            expected,
        }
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
    pub fn evidence(&self) -> serde_json::Value {
        serde_json::json!({"epoch":self.epoch,"synchronized":self.synchronized,
            "reset_pending":self.reset_pending,"queued_desired":self.desired.values().collect::<Vec<_>>(),
            "confirmed_pressed":self.confirmed.values().collect::<Vec<_>>(),"blocked_physical_keys":self.blocked.len(),
            "unobserved_held_virtual_keys":self.unobserved_held,
            "suppressed_remote_downs":self.suppressed_remote_downs,"reason":self.reason})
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
}
