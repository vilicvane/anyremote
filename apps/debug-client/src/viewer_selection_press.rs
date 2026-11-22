//! A physical primary-button press can start on a parked HWND before the
//! server has selected its attachment. A second physical click may arrive
//! during the same round trip. Both belong to that HWND and the original scene.
use super::{Event, SurfacePoint};
use crate::{
    input_gate::{hit_surface, in_view},
    input_state::same_mapping,
};
use anyremote_input::Button;
use anyremote_session::media::VideoHeader;
use std::time::{Duration, Instant};

pub(crate) struct SelectionPress {
    frame: VideoHeader,
    target: u64,
    first: Stroke,
    second: Option<Stroke>,
    expires: Instant,
}

struct Stroke {
    down: SurfacePoint,
    motion: Option<SurfacePoint>,
    up: Option<SurfacePoint>,
}

impl Stroke {
    fn new(down: SurfacePoint) -> Self {
        Self {
            down,
            motion: None,
            up: None,
        }
    }

    fn events(self, route: (u64, u64)) -> impl Iterator<Item = Event> {
        let point = |p: SurfacePoint| SurfacePoint {
            route: Some(route),
            ..p
        };
        [
            Some(Event::Button(point(self.down), Button::Left, true)),
            self.motion.map(|p| Event::Move(point(p))),
            self.up
                .map(|p| Event::Button(point(p), Button::Left, false)),
        ]
        .into_iter()
        .flatten()
    }
}

fn target(point: SurfacePoint, frame: &VideoHeader) -> Option<u64> {
    // A nonzero press ID identifies an unmodified left DOWN on this viewer.
    let pixel = point.in_frame(frame)?;
    if point.press == 0 || !in_view(pixel, frame.size, &frame.mapping) {
        return None;
    }
    let (_, _, surfaces) = frame.mapping.window()?;
    Some(hit_surface(pixel, frame.size, surfaces)?.window_id)
}

impl SelectionPress {
    pub fn start(point: SurfacePoint, frame: &VideoHeader, now: Instant) -> Option<Self> {
        Some(Self {
            target: target(point, frame)?,
            frame: frame.clone(),
            first: Stroke::new(point),
            second: None,
            // Never deliver a click long after the user made it, even if the
            // selection protocol is still waiting on an unrelated cleanup.
            expires: now + Duration::from_millis(500),
        })
    }

    pub fn matches(&self, frame: &VideoHeader, now: Instant) -> bool {
        now < self.expires
            && self.frame.attachment == frame.attachment
            && self.frame.stream_id == frame.stream_id
            && self.frame.generation == frame.generation
            && self.frame.size == frame.size
            && same_mapping(&self.frame.mapping, &frame.mapping)
    }

    /// Admit at most two successive primary presses on the same source surface.
    /// Focus loss, chords, or a changed scene invalidate the buffered input.
    pub fn observe(&mut self, event: &Event, frame: &VideoHeader, now: Instant) -> bool {
        if !self.matches(frame, now) {
            return false;
        }
        if let Event::Button(p, Button::Left, true) = *event {
            if self.first.up.is_none()
                || self.second.is_some()
                || p.press == self.first.down.press
                || target(p, frame) != Some(self.target)
            {
                return false;
            }
            self.second = Some(Stroke::new(p));
            return true;
        }
        let stroke = self.second.as_mut().unwrap_or(&mut self.first);
        match *event {
            Event::Focus(true) => true,
            Event::Move(_) if stroke.up.is_some() => true,
            Event::Move(p) | Event::Button(p, Button::Left, false)
                if stroke.up.is_none()
                    && p.press == stroke.down.press
                    && p.signed_in_frame(frame).is_some() =>
            {
                if matches!(event, Event::Move(_)) {
                    stroke.motion = Some(p);
                } else {
                    stroke.up = Some(p);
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
        let route = (frame.attachment, frame.mapping_id);
        Some(
            [Some(self.first), self.second]
                .into_iter()
                .flatten()
                .flat_map(move |s| s.events(route)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header, surfaces};

    #[test]
    fn double_click_waits_for_selection_without_fabricating_a_release_or_extending_its_deadline() {
        let mut painted = header(7, 11);
        let mut popup = surfaces(&mut painted)[0].clone();
        popup.window_id = 21;
        popup.geometry.window = [50, 0, 80, 100];
        popup.geometry.client = popup.geometry.window;
        surfaces(&mut painted).insert(0, popup);
        let now = Instant::now();
        let later = now + Duration::from_millis(420);
        let point = |press, x| SurfacePoint {
            screen: None,
            route: Some((painted.attachment, painted.mapping_id)),
            point: Some([x, 25]),
            signed: Some([x, 25]),
            press,
        };
        let button = |p, down| Event::Button(p, Button::Left, down);
        let first = point(10, 20);
        let second = point(11, 21);
        let started = || SelectionPress::start(first, &painted, now).unwrap();
        let once = || {
            let mut press = started();
            assert!(press.observe(&button(first, false), &painted, now));
            press
        };
        let twice = || {
            let mut press = once();
            assert!(press.observe(&button(second, true), &painted, later));
            press
        };
        let events = |press: SelectionPress| {
            press
                .events(&painted, later)
                .unwrap()
                .map(|event| match event {
                    Event::Button(p, Button::Left, down) => (p.press, down),
                    _ => panic!("unexpected event"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(events(twice()), [(10, true), (10, false), (11, true)]);
        let mut complete = twice();
        assert!(complete.observe(&button(second, false), &painted, later));
        assert_eq!(
            events(complete),
            [(10, true), (10, false), (11, true), (11, false)]
        );
        assert!(!started().observe(&button(second, true), &painted, now));
        assert!(!once().observe(&button(first, true), &painted, later));
        assert!(!once().observe(&button(point(11, 60), true), &painted, later));
        assert!(!twice().observe(&button(first, false), &painted, later));
        assert!(!twice().observe(&Event::Focus(false), &painted, later));
        assert!(
            twice()
                .events(&painted, now + Duration::from_millis(500))
                .is_none()
        );
        let mut another = painted.clone();
        another.attachment += 1;
        assert!(twice().events(&another, later).is_none());
    }

    #[test]
    fn fresh_selection_preserves_one_real_press_across_frames_of_the_same_scene() {
        let now = Instant::now();
        let first = header(7, 11);
        let later = header(9, 12);
        let point = |mapping, x| SurfacePoint {
            screen: None,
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
