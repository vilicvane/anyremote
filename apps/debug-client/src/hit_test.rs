//! A host hit test arbitrates one physical press. Buffered input belongs to
//! that press and may only continue in the same displayed window family.
// The portable tests exercise this state without its native event adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use crate::input_state::{Pointer, same_mapping};
use anyremote_input::{Button, RawKey};
use anyremote_session::{ServerEvent, WindowHit, media::VideoHeader};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(crate) enum Input {
    Pointer(Pointer, u64),
    Key(RawKey),
}

#[derive(Clone, Copy)]
pub(crate) enum GestureOutcome {
    Started,
    Forward,
    Released,
    Cancelled,
}

impl GestureOutcome {
    /// A chord or a border the local window cannot resize stays with the APP.
    /// A changed focus/attachment invalidates the whole buffered sequence.
    pub fn remote(self, chord_before_release: bool) -> Option<bool> {
        match self {
            Self::Cancelled => None,
            Self::Started => Some(false),
            Self::Released => Some(chord_before_release),
            Self::Forward => Some(true),
        }
    }
}

pub(crate) fn modifier(key: u16) -> bool {
    matches!(key,0x10..=0x12 | 0x5b..=0x5c | 0xa0..=0xa5)
}

/// The low word of a Win32 mouse message carries Shift, Ctrl and all five
/// button states. Alt and the Windows keys are observed separately.
pub(crate) fn solo_left(flags: usize, system_modifier: bool) -> bool {
    flags & 0x7f == 1 && !system_modifier
}

pub(crate) struct HitTest {
    pub request: u64,
    pub window: u64,
    pub point: [i32; 2],
    pub press: u64,
    frame: VideoHeader,
    pub deadline: Instant,
    pub following: VecDeque<Input>,
    pub chord: bool,
    pub released: bool,
    pub waiting_native: bool,
}

impl HitTest {
    pub fn new(
        request: u64,
        window: u64,
        point: [i32; 2],
        press: u64,
        frame: &VideoHeader,
        now: Instant,
    ) -> Self {
        Self {
            request,
            window,
            point,
            press,
            frame: frame.clone(),
            deadline: now + Duration::from_secs(2),
            following: VecDeque::new(),
            chord: false,
            released: false,
            waiting_native: false,
        }
    }

    pub fn current(&self, frame: &VideoHeader, now: Instant) -> bool {
        now < self.deadline
            && frame.attachment == self.frame.attachment
            && frame.size == self.frame.size
            && same_mapping(&self.frame.mapping, &frame.mapping)
    }

    pub fn result(&self, event: &ServerEvent) -> Option<WindowHit> {
        match event {
            ServerEvent::WindowHitTest {
                request_id,
                attachment,
                mapping_id,
                window_id,
                point,
                hit,
                ..
            } if request_id.get() == self.request
                && *attachment == self.frame.attachment
                && *mapping_id == self.frame.mapping_id
                && *window_id == self.window
                && *point == self.point =>
            {
                Some(*hit)
            }
            _ => None,
        }
    }

    pub fn push(&mut self, input: Input) -> bool {
        if !self.released {
            match input {
                Input::Pointer(
                    Pointer::Button {
                        button: Button::Left,
                        down: false,
                        ..
                    },
                    _,
                ) => self.released = true,
                Input::Pointer(
                    Pointer::Button {
                        button, down: true, ..
                    },
                    _,
                ) if button != Button::Left => self.chord = true,
                Input::Pointer(Pointer::Wheel { .. }, _) => self.chord = true,
                Input::Key(key) if key.down && modifier(key.key.virtual_key) => self.chord = true,
                _ => {}
            }
        }
        if matches!(input, Input::Pointer(Pointer::Move(_), _))
            && matches!(
                self.following.back(),
                Some(Input::Pointer(Pointer::Move(_), _))
            )
        {
            self.following.pop_back();
        }
        if self.following.len() >= 32 {
            return false;
        }
        self.following.push_back(input);
        true
    }

    /// Events through the matching UP belong to the locally owned gesture.
    /// Following clicks retain their individual physical press identities.
    pub fn consume_local_press(&mut self) -> bool {
        while let Some(input) = self.following.pop_front() {
            if matches!(
                input,
                Input::Pointer(
                    Pointer::Button {
                        button: Button::Left,
                        down: false,
                        ..
                    },
                    _
                )
            ) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header, surfaces};
    use anyremote_session::RequestId;

    fn query(now: Instant) -> HitTest {
        HitTest::new(5, 20, [20, 15], 41, &header(8, 1), now)
    }
    fn reply() -> ServerEvent {
        ServerEvent::WindowHitTest {
            supports_root_drag: false,
            request_id: RequestId::new(5).unwrap(),
            attachment: 10,
            mapping_id: 8,
            window_id: 20,
            point: [20, 15],
            hit: WindowHit::Caption,
        }
    }
    fn button(press: u64, down: bool) -> Input {
        Input::Pointer(
            Pointer::Button {
                button: Button::Left,
                down,
                point: [20, 15],
            },
            press,
        )
    }
    #[test]
    fn host_must_echo_the_press_and_painted_scene_must_still_match() {
        let now = Instant::now();
        let query = query(now);
        assert_eq!(query.result(&reply()), Some(WindowHit::Caption));
        let mut wrong = reply();
        if let ServerEvent::WindowHitTest { point, .. } = &mut wrong {
            point[0] += 1;
        }
        assert_eq!(query.result(&wrong), None);
        let mut newer = header(19, 1);
        assert!(query.current(&newer, now));
        surfaces(&mut newer)[0].geometry.client[0] += 1;
        assert!(!query.current(&newer, now));
        assert!(!query.current(&header(8, 1), query.deadline));
        let mut replacement = header(8, 1);
        replacement.attachment += 1;
        assert!(!query.current(&replacement, now));
    }
    #[test]
    fn delayed_caption_reply_after_up_cannot_take_a_new_press() {
        let mut query = query(Instant::now());
        for x in 0..200 {
            assert!(query.push(Input::Pointer(Pointer::Move([x, 1]), 41)));
        }
        assert_eq!(query.following.len(), 1);
        assert!(query.push(button(41, false)));
        assert!(query.push(button(42, true)));
        assert!(!query.consume_local_press());
        assert!(matches!(
            query.following.pop_front(),
            Some(Input::Pointer(Pointer::Button { down: true, .. }, 42))
        ));
        assert!(query.following.is_empty());
    }
    #[test]
    fn pending_events_are_bounded_and_a_held_press_can_enter_local_move() {
        let mut query = query(Instant::now());
        for _ in 0..32 {
            assert!(query.push(Input::Pointer(
                Pointer::Wheel {
                    point: [20, 15],
                    delta: 120,
                    horizontal: false
                },
                41
            )));
        }
        assert!(!query.push(button(41, false)));
        // The caller cancels overflow. A solitary confirmed, still-held press
        // is independently rechecked against native capture before entering User32.
        let mut pending = HitTest::new(7, 20, [20, 15], 44, &header(9, 1), Instant::now());
        assert!(pending.consume_local_press());
    }
    #[test]
    fn exclusive_left_and_pending_chords_preserve_remote_input_order() {
        assert!(solo_left(1, false));
        for mask in [2, 4, 8, 16, 32, 64] {
            assert!(!solo_left(1 | mask, false));
        }
        assert!(!solo_left(1, true));
        let right = Input::Pointer(
            Pointer::Button {
                point: [20, 15],
                button: Button::Right,
                down: true,
            },
            0,
        );
        let mut first = query(Instant::now());
        assert!(first.push(right));
        assert!(first.chord);
        assert!(matches!(
            first.following.front(),
            Some(Input::Pointer(
                Pointer::Button {
                    button: Button::Right,
                    ..
                },
                _
            ))
        ));
        let ctrl = Input::Key(RawKey::from_win32_message(0x100, 0xa2, 0x001d0001).unwrap());
        let mut late = query(Instant::now());
        late.waiting_native = true;
        assert!(late.push(ctrl));
        assert!(late.chord);
        let mut separate = query(Instant::now());
        assert!(separate.push(button(41, false)));
        assert!(separate.push(ctrl));
        assert!(separate.released && !separate.chord);
    }

    #[test]
    fn failed_native_takeover_never_injects_a_delayed_down() {
        assert_eq!(GestureOutcome::Cancelled.remote(false), None);
        assert_eq!(GestureOutcome::Cancelled.remote(true), None);
        assert_eq!(GestureOutcome::Released.remote(false), Some(false));
        assert_eq!(GestureOutcome::Started.remote(false), Some(false));
        assert_eq!(GestureOutcome::Forward.remote(false), Some(true));
        assert_eq!(GestureOutcome::Released.remote(true), Some(true));
    }
}
