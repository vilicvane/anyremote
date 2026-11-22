//! A physical primary-button press can start on a parked HWND before the
//! server has selected its attachment. Retain only that gesture on that HWND.
use super::{Event, SurfacePoint};
use crate::{input_gate::in_view, input_state::same_mapping};
use anyremote_input::Button;
use anyremote_session::media::VideoHeader;
use std::time::{Duration, Instant};

pub(crate) struct SelectionPress {
    frame: VideoHeader,
    down: SurfacePoint,
    motion: Option<SurfacePoint>,
    up: Option<SurfacePoint>,
    expires: Instant,
}

impl SelectionPress {
    pub fn start(point: SurfacePoint, frame: &VideoHeader, now: Instant) -> Option<Self> {
        let pixel = point.in_frame(frame)?;
        // A nonzero press ID is assigned only to a physical, unmodified left DOWN.
        (point.press != 0 && in_view(pixel, frame.size, &frame.mapping)).then(|| Self {
            frame: frame.clone(),
            down: point,
            motion: None,
            up: None,
            // Never deliver a click long after the user made it, even if the
            // selection protocol is still waiting on an unrelated cleanup.
            expires: now + Duration::from_millis(500),
        })
    }

    fn matches(&self, frame: &VideoHeader, now: Instant) -> bool {
        now < self.expires
            && self.frame.attachment == frame.attachment
            && self.frame.stream_id == frame.stream_id
            && self.frame.generation == frame.generation
            && self.frame.size == frame.size
            && same_mapping(&self.frame.mapping, &frame.mapping)
    }

    /// A focus change, another press, a chord, or a different painted scene
    /// invalidates the gesture. Hover after the UP does not belong to it.
    pub fn observe(&mut self, event: &Event, frame: &VideoHeader, now: Instant) -> bool {
        if !self.matches(frame, now) {
            return false;
        }
        match *event {
            Event::Focus(true) => true,
            Event::Move(_) if self.up.is_some() => true,
            Event::Move(p) | Event::Button(p, Button::Left, false)
                if self.up.is_none()
                    && p.press == self.down.press
                    && p.signed_in_frame(frame).is_some() =>
            {
                if matches!(event, Event::Move(_)) {
                    self.motion = Some(p);
                } else {
                    self.up = Some(p);
                }
                true
            }
            _ => false,
        }
    }

    /// Coordinates were resolved against the actual original pixels. Only
    /// advance the frame ID when the same surface geometry is still presented.
    pub fn events(
        self,
        frame: &VideoHeader,
        now: Instant,
    ) -> Option<impl Iterator<Item = Event> + use<>> {
        if !self.matches(frame, now) {
            return None;
        }
        let point = |p: SurfacePoint| SurfacePoint {
            route: Some((frame.attachment, frame.mapping_id)),
            ..p
        };
        Some(
            [
                Some(Event::Button(point(self.down), Button::Left, true)),
                self.motion.map(|p| Event::Move(point(p))),
                self.up
                    .map(|p| Event::Button(point(p), Button::Left, false)),
            ]
            .into_iter()
            .flatten(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header, surfaces};

    #[test]
    fn fresh_selection_preserves_one_real_press_across_frames_of_the_same_scene() {
        let now = Instant::now();
        let first = header(7, 11);
        let later = header(9, 12);
        let point = |mapping, x| SurfacePoint {
            route: Some((first.attachment, mapping)),
            point: Some([x, 25]),
            signed: Some([x, 25]),
            press: 68,
        };
        let start = || SelectionPress::start(point(7, 20), &first, now).unwrap();
        let mut press = start();
        assert!(press.observe(&Event::Move(point(9, 21)), &later, now));
        assert!(press.observe(
            &Event::Button(point(9, 22), Button::Left, false),
            &later,
            now
        ));
        let events: Vec<_> = press.events(&later, now).unwrap().collect();
        assert!(
            matches!(&events[..], [Event::Button(d, Button::Left, true), Event::Move(m), Event::Button(u, Button::Left, false)]
            if [d,m,u].map(|p| p.in_frame(&later)) == [Some([20,25]),Some([21,25]),Some([22,25])])
        );
        assert!(!start().observe(&Event::CaptureLost, &later, now));
        assert!(!start().observe(&Event::Focus(false), &later, now));
        assert!(!start().observe(
            &Event::Button(point(9, 22), Button::Right, true),
            &later,
            now
        ));
        assert!(
            start()
                .events(&later, now + Duration::from_secs(1))
                .is_none()
        );
        let mut changed = later.clone();
        surfaces(&mut changed)[0].geometry.layout_revision += 1;
        assert!(start().events(&changed, now).is_none());
        changed = later.clone();
        changed.attachment += 1;
        assert!(start().events(&changed, now).is_none());
    }
}
