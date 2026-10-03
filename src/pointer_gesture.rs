//! Press identity and fixed-coordinate mapping, independent of image epochs.
use crate::remote_wire::PointerState;

#[derive(Debug, Clone, Copy)]
pub struct Gesture {
    pub id: u64,
    pub anchor: [i32; 2],
    pub origin: [i32; 2],
    pub hit: i32,
    pub system_hit: Option<i32>,
}

#[derive(Default)]
pub struct Gestures {
    pub last_id: u64,
    pub active: Option<Gesture>,
    pub finished: Option<Gesture>,
}
impl Gestures {
    pub fn can_begin(&self, id: u64) -> bool {
        id > self.last_id && self.active.is_none()
    }
    pub fn begin(&mut self, gesture: Gesture) -> bool {
        if !self.can_begin(gesture.id) {
            return false;
        }
        self.last_id = gesture.id;
        self.active = Some(gesture);
        self.finished = None;
        true
    }
    pub fn matches(&self, id: u64) -> bool {
        self.active.is_some_and(|g| g.id == id)
    }
    pub fn stale(&self, id: u64) -> bool {
        !self.matches(id)
    }
    pub fn already_finished(&self, id: u64) -> bool {
        self.active.is_none() && self.finished.is_some_and(|g| g.id == id)
    }
    pub fn finish(&mut self) {
        self.finished = self.active.take().or(self.finished);
    }
    pub fn snapshot(&self, origin: [i32; 2]) -> PointerState {
        self.active.or(self.finished).map_or(
            PointerState {
                gesture_id: self.last_id,
                ..Default::default()
            },
            |g| PointerState {
                gesture_id: g.id,
                held: self.active.is_some(),
                buttons: if self.active.is_some() { 1 } else { 0 },
                system_hit: g.system_hit,
                offset: [
                    origin[0].saturating_sub(g.origin[0]),
                    origin[1].saturating_sub(g.origin[1]),
                ],
            },
        )
    }
}
pub fn anchored_point(anchor: [i32; 2], delta: [i32; 2]) -> Option<[i32; 2]> {
    Some([
        anchor[0].checked_add(delta[0])?,
        anchor[1].checked_add(delta[1])?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    fn gesture(id: u64) -> Gesture {
        Gesture {
            id,
            anchor: [180, 124],
            origin: [100, 100],
            hit: 2,
            system_hit: None,
        }
    }
    #[test]
    fn late_finish_cannot_release_a_new_press() {
        let mut state = Gestures::default();
        assert!(state.begin(gesture(1)));
        assert!(!state.begin(gesture(2)));
        state.active = None;
        assert!(!state.begin(gesture(1)));
        assert!(state.begin(gesture(2)));
        assert!(state.stale(1));
        assert!(state.matches(2));
        assert!(!state.already_finished(1));
        state.finish();
        assert!(state.already_finished(2));
        assert!(!state.already_finished(1));
        assert!(state.begin(gesture(3)));
        assert!(!state.already_finished(2));
    }
    #[test]
    fn displacement_does_not_accumulate_window_motion() {
        let mut state = Gestures::default();
        state.begin(gesture(1));
        for delta in [20, 40, 60] {
            assert_eq!(
                anchored_point(state.active.unwrap().anchor, [delta, 0]),
                Some([180 + delta, 124])
            );
            assert_eq!(state.snapshot([100 + delta, 100]).offset, [delta, 0]);
        }
    }
    #[test]
    fn negative_displacement_and_overflow_are_explicit() {
        assert_eq!(anchored_point([20, 30], [-50, -40]), Some([-30, -10]));
        assert_eq!(anchored_point([i32::MAX, 0], [1, 0]), None);
    }
}
