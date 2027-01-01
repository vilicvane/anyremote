//! Buffer the native input that selected a parked viewer while its own
//! attachment is being activated. Replay only against the same presented scene.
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
    target: Option<u64>,
    mapped: bool,
    pub(crate) waiting_for_layout: bool,
    pub(crate) requested_focus: bool,
    pub(crate) rechecked_foreground: bool,
    contact: u64,
    contacts: usize,
    held: Vec<Button>,
    events: Vec<Event>,
    expires: Instant,
}

fn target(point: SurfacePoint, frame: &VideoHeader) -> Option<u64> {
    let pixel = point.in_frame(frame)?;
    if !in_view(pixel, frame.size, &frame.mapping) {
        return None;
    }
    let (_, _, surfaces) = frame.mapping.window()?;
    Some(hit_surface(pixel, frame.size, surfaces)?.window_id)
}

fn contact(p: SurfacePoint, mapped: bool) -> u64 {
    if mapped { p.contact } else { p.press }
}

fn translated_selection_scene(old: &VideoHeader, next: &VideoHeader) -> bool {
    let (Some((id, _, before)), Some((root, _, after))) =
        (old.mapping.window(), next.mapping.window())
    else {
        return false;
    };
    if next.mapping_id <= old.mapping_id
        || next.attachment != old.attachment
        || next.stream_id != old.stream_id
        || next.generation != old.generation
        || next.size != old.size
        || id != root
        || before.len() != after.len()
    {
        return false;
    }
    let [x, y] = old.mapping.origin();
    let [nx, ny] = next.mapping.origin();
    let delta = [i64::from(nx) - i64::from(x), i64::from(ny) - i64::from(y)];
    let moved = |a: &[i32], b: &[i32]| {
        a.iter()
            .zip(b)
            .enumerate()
            .all(|(i, (&u, &v))| i64::from(v) - i64::from(u) == delta[i % 2])
    };
    before.iter().zip(after).all(|(a, b)| {
        a.window_id == b.window_id
            && a.enabled == b.enabled
            && b.geometry.layout_revision >= a.geometry.layout_revision
            && moved(&a.geometry.client, &b.geometry.client)
            && moved(&a.geometry.window, &b.geometry.window)
            && moved(&a.geometry.capture_origin, &b.geometry.capture_origin)
    })
}

impl SelectionPress {
    pub fn start(
        point: SurfacePoint,
        button: Button,
        mapped: bool,
        frame: &VideoHeader,
        now: Instant,
    ) -> Option<Self> {
        let contact = contact(point, mapped);
        if contact == 0 || (!mapped && button != Button::Left) {
            return None;
        }
        Some(Self {
            frame: frame.clone(),
            target: Some(target(point, frame)?),
            mapped,
            waiting_for_layout: false,
            requested_focus: false,
            rechecked_foreground: false,
            contact,
            contacts: 1,
            held: vec![button],
            events: vec![Event::Button(point, button, true)],
            // Native selection may be waiting for an unrelated cleanup. Never
            // inject an old press when the user later returns to this HWND.
            expires: now + Duration::from_millis(500),
        })
    }

    pub fn from_key(
        key: anyremote_input::RawKey,
        mapped: bool,
        frame: &VideoHeader,
        now: Instant,
    ) -> Option<Self> {
        frame.mapping.window()?;
        Some(Self {
            frame: frame.clone(),
            target: None,
            mapped,
            waiting_for_layout: false,
            requested_focus: false,
            rechecked_foreground: false,
            contact: 0,
            contacts: 0,
            held: Vec::new(),
            events: vec![Event::Key(key)],
            // The selected window's activation and keyboard-reset handshake.
            expires: now + Duration::from_secs(5),
        })
    }

    /// Before a remote foreground decision, this queue contains only locally
    /// observed keyboard transitions. A fresh post-release catalog may prove
    /// that the original application kept focus throughout a passive drop.
    pub fn on_original_source(mut self, frame: &VideoHeader, now: Instant) -> Option<Self> {
        if now >= self.expires || !self.events.iter().all(|e| matches!(e, Event::Key(_))) {
            return None;
        }
        self.frame = frame.clone();
        Some(self)
    }

    pub fn starts_with_key(&self) -> bool {
        matches!(self.events.first(), Some(Event::Key(_)))
    }

    pub fn discard_before_click(&mut self) -> bool {
        let Some(first) = self
            .events
            .iter()
            .position(|e| matches!(e, Event::Button(_, _, true)))
        else {
            return false;
        };
        self.events.drain(..first);
        true
    }

    pub fn matches(&self, frame: &VideoHeader, now: Instant) -> bool {
        if now >= self.expires
            || self.frame.attachment != frame.attachment
            || self.frame.stream_id != frame.stream_id
            || self.frame.generation != frame.generation
            || self.frame.size != frame.size
        {
            return false;
        }
        if same_mapping(&self.frame.mapping, &frame.mapping)
            || (self.waiting_for_layout && translated_selection_scene(&self.frame, frame))
        {
            return true;
        }
        // Tolerate unrelated transient surfaces (such as File Explorer hover
        // tooltips appearing or disappearing as an unfocused window activates)
        // when the root and clicked target surface keep identical geometry.
        let (Some((old_root, old_geom, old_surfaces)), Some((new_root, new_geom, new_surfaces))) =
            (self.frame.mapping.window(), frame.mapping.window())
        else {
            return false;
        };
        if old_root != new_root
            || old_geom.layout_revision != new_geom.layout_revision
            || old_geom.window != new_geom.window
            || old_geom.client != new_geom.client
            || old_geom.capture_origin != new_geom.capture_origin
        {
            return false;
        }
        let Some(target_id) = self.target else {
            return false;
        };
        let Some(old_target) = old_surfaces.iter().find(|s| s.window_id == target_id) else {
            return false;
        };
        let Some(new_target) = new_surfaces.iter().find(|s| s.window_id == target_id) else {
            return false;
        };
        if old_target.enabled != new_target.enabled
            || old_target.geometry.layout_revision != new_target.geometry.layout_revision
            || old_target.geometry.window != new_target.geometry.window
            || old_target.geometry.client != new_target.geometry.client
            || old_target.geometry.capture_origin != new_target.geometry.capture_origin
        {
            return false;
        }
        match self.events.first() {
            Some(Event::Button(point, _, true)) => point
                .in_frame(&self.frame)
                .and_then(|pixel| hit_surface(pixel, frame.size, new_surfaces))
                .is_some_and(|s| s.window_id == target_id),
            _ => true,
        }
    }

    pub fn observe(&mut self, event: &Event, frame: &VideoHeader, now: Instant) -> bool {
        if !self.matches(frame, now) || self.events.len() >= super::MAX_EVENTS {
            return false;
        }
        let recorded = match *event {
            Event::Focus(true) | Event::PassiveFocus => return true,
            Event::Move(_) if self.held.is_empty() => return true,
            Event::Move(p) if self.same_contact(p, frame) => Event::Move(p),
            Event::Wheel(p, delta, horizontal) if self.mapped && self.same_contact(p, frame) => {
                Event::Wheel(p, delta, horizontal)
            }
            Event::Key(key)
                if self.mapped || self.held.is_empty() || crate::hit_test::drop_modifier(key) =>
            {
                Event::Key(key)
            }
            Event::Button(p, button, down) => {
                if down && self.held.is_empty() {
                    let next = contact(p, self.mapped);
                    let Some(hit) = target(p, frame) else {
                        return false;
                    };
                    if (!self.mapped && (button != Button::Left || self.contacts >= 2))
                        || next == 0
                        || next == self.contact
                        || self.target.is_some_and(|old| old != hit)
                    {
                        return false;
                    }
                    self.target = Some(hit);
                    self.contact = next;
                    self.contacts += 1;
                } else if !self.same_contact(p, frame) || (down && !self.mapped) {
                    return false;
                }
                if down == self.held.contains(&button) {
                    return false;
                }
                if down {
                    self.held.push(button);
                } else {
                    self.held.retain(|b| *b != button);
                }
                Event::Button(p, button, down)
            }
            _ => return false,
        };
        self.events.push(recorded);
        true
    }

    fn same_contact(&self, p: SurfacePoint, frame: &VideoHeader) -> bool {
        !self.held.is_empty()
            && contact(p, self.mapped) == self.contact
            && p.signed_in_frame(frame).is_some()
    }

    /// Only the original surface may advance to an equivalent presentation.
    /// Preserve other mappings' actual IDs and explicit gaps at dispatch time.
    pub fn events(
        self,
        frame: &VideoHeader,
        now: Instant,
    ) -> Option<impl Iterator<Item = Event> + use<>> {
        if !self.matches(frame, now) {
            return None;
        }
        let route = (frame.attachment, frame.mapping_id);
        Some(self.events.into_iter().map(move |mut event| {
            if let Event::Button(p, ..) | Event::Move(p) | Event::Wheel(p, ..) = &mut event {
                if let Some(over) = &mut p.landing
                    && p.route == Some((over.attachment, over.mapping_id))
                {
                    over.mapping_id = route.1;
                }
                p.route = Some(route);
            }
            event
        }))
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
            ..Default::default()
        };
        let button = |p, down| Event::Button(p, Button::Left, down);
        let first = point(10, 20);
        let second = point(11, 21);
        let started = || SelectionPress::start(first, Button::Left, false, &painted, now).unwrap();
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
    fn a_press_waiting_on_placement_survives_only_a_translation_of_its_original_scene() {
        let now = Instant::now();
        let original = header(2, 3);
        let mut changed = header(3, 4);
        let geometry = crate::test_support::geometry(&mut changed);
        geometry.window = [25, 50, 125, 150];
        geometry.client = geometry.window;
        geometry.capture_origin = [25, 50];
        surfaces(&mut changed)[0].geometry = geometry.clone();
        let point = SurfacePoint {
            route: Some((original.attachment, original.mapping_id)),
            point: Some([12, 25]),
            signed: Some([12, 25]),
            press: 7,
            ..Default::default()
        };
        let mut press = SelectionPress::start(point, Button::Left, false, &original, now).unwrap();
        assert!(!press.matches(&changed, now));
        press.waiting_for_layout = true;
        assert!(press.matches(&changed, now));
        surfaces(&mut changed)[0].geometry.layout_revision += 1;
        surfaces(&mut changed)[0].foreground = true;
        assert!(press.matches(&changed, now));
        surfaces(&mut changed)[0].enabled = false;
        assert!(!press.matches(&changed, now));
    }

    #[test]
    fn first_typing_on_a_focused_drop_target_precedes_its_next_click() {
        let now = Instant::now();
        let frame = header(20, 7);
        let down = anyremote_input::RawKey::from_win32_message(0x100, 0x36, 0x00070001).unwrap();
        let up = anyremote_input::RawKey::from_win32_message(0x101, 0x36, 0xc0070001).unwrap();
        let point = SurfacePoint {
            route: Some((frame.attachment, frame.mapping_id)),
            point: Some([12, 25]),
            signed: Some([12, 25]),
            press: 3,
            ..Default::default()
        };
        let mut other = frame.clone();
        other.attachment += 1;
        for needs_click in [false, true] {
            let mut pending = SelectionPress::from_key(down, false, &frame, now).unwrap();
            assert!(pending.starts_with_key());
            assert!(!pending.matches(&other, now));
            assert!(!pending.matches(&frame, now + Duration::from_secs(5)));
            assert!(pending.observe(&Event::Key(up), &frame, now));
            assert!(pending.observe(&Event::Button(point, Button::Left, true), &frame, now));
            assert!(pending.observe(&Event::Button(point, Button::Left, false), &frame, now));
            if needs_click {
                assert!(pending.discard_before_click());
            }
            let events: Vec<_> = pending.events(&frame, now).unwrap().collect();
            if needs_click {
                assert!(matches!(
                    &events[..],
                    [Event::Button(_, _, true), Event::Button(_, _, false)]
                ));
            } else {
                assert!(
                    matches!(&events[..], [Event::Key(a), Event::Key(b), Event::Button(_, _, true), Event::Button(_, _, false)] if *a == down && *b == up)
                );
            }
        }
    }

    #[test]
    fn selecting_a_background_window_keeps_drag_modifiers_in_physical_order() {
        let now = Instant::now();
        let frame = header(2, 3);
        let point = SurfacePoint {
            route: Some((frame.attachment, frame.mapping_id)),
            point: Some([12, 25]),
            signed: Some([12, 25]),
            press: 7,
            ..Default::default()
        };
        let ctrl = anyremote_input::RawKey::from_win32_message(0x100, 0x11, 0x001d0001).unwrap();
        let mut selection = SelectionPress::start(point, Button::Left, false, &frame, now).unwrap();
        for e in [
            Event::Key(ctrl),
            Event::Move(point),
            Event::Button(point, Button::Left, false),
        ] {
            assert!(selection.observe(&e, &frame, now));
        }
        let digit = anyremote_input::RawKey::from_win32_message(0x100, 0x36, 0x00070001).unwrap();
        let up = anyremote_input::RawKey::from_win32_message(0x101, 0x36, 0xc0070001).unwrap();
        assert!(selection.observe(&Event::Key(digit), &frame, now));
        assert!(selection.observe(&Event::Key(up), &frame, now));
        let steps = selection.events(&frame, now).unwrap().collect::<Vec<_>>();
        assert!(
            matches!(steps.as_slice(), [Event::Button(_, Button::Left, true),
            Event::Key(k), Event::Move(_), Event::Button(_, Button::Left, false),
            Event::Key(d), Event::Key(u)] if (*k, *d, *u) == (ctrl, digit, up))
        );
    }

    #[test]
    fn a_parked_secondary_button_drag_preserves_chords_and_the_other_mappings_identity() {
        let now = Instant::now();
        let frame = header(2, 3);
        let next_frame = header(3, 4);
        let origin = anyremote_session::MappedPointerPoint {
            attachment: frame.attachment,
            mapping_id: 2,
            point: [15, 25],
        };
        let target = anyremote_session::MappedPointerPoint {
            attachment: 42,
            mapping_id: 17,
            point: [0, 14],
        };
        let p = SurfacePoint {
            contact: 4,
            route: Some((frame.attachment, 2)),
            point: Some(origin.point),
            signed: Some(origin.point),
            landing: Some(origin),
            ..Default::default()
        };
        let b = SurfacePoint {
            signed: Some([-55, 15]),
            point: None,
            landing: Some(target),
            ..p
        };
        let mut press = SelectionPress::start(p, Button::Right, true, &frame, now).unwrap();
        for event in [
            Event::Move(b),
            Event::Button(b, Button::Left, true),
            Event::Button(b, Button::Right, false),
            Event::Button(p, Button::Left, false),
        ] {
            assert!(press.observe(&event, &frame, now));
        }
        let replay: Vec<_> = press.events(&next_frame, now).unwrap().collect();
        let [
            Event::Button(d, Button::Right, true),
            Event::Move(m),
            Event::Button(l, Button::Left, true),
            Event::Button(r, Button::Right, false),
            Event::Button(u, Button::Left, false),
        ] = replay.as_slice()
        else {
            panic!("wrong physical transition order")
        };
        assert_eq!([m, l, r].map(|p| p.landing), [Some(target); 3]);
        assert_eq!(
            [d, u].map(|p| p.landing),
            [Some(anyremote_session::MappedPointerPoint {
                mapping_id: 3,
                ..origin
            }); 2]
        );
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
            ..Default::default()
        };
        let start =
            || SelectionPress::start(point(7, 20), Button::Left, false, &first, now).unwrap();
        let mut press = start();
        for x in [81, 21, 81] {
            assert!(press.observe(&Event::Move(point(9, x)), &later, now));
        }
        assert!(press.observe(
            &Event::Button(point(9, 22), Button::Left, false),
            &later,
            now
        ));
        let events: Vec<_> = press.events(&later, now).unwrap().collect();
        assert!(
            matches!(&events[..], [Event::Button(d, Button::Left, true), Event::Move(a), Event::Move(b), Event::Move(c), Event::Button(u, Button::Left, false)]
            if [d,a,b,c,u].map(|p| p.in_frame(&later)) == [20,81,21,81,22].map(|x| Some([x,25])))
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

    #[test]
    fn selection_press_survives_transient_tooltip_surface_changes() {
        let now = Instant::now();
        let mut with_tooltip = header(7, 11);
        let mut tooltip = surfaces(&mut with_tooltip)[0].clone();
        tooltip.window_id = 999;
        tooltip.geometry.window = [200, 10, 260, 30];
        tooltip.geometry.client = [200, 10, 260, 30];
        surfaces(&mut with_tooltip).push(tooltip);

        let without_tooltip = header(9, 12);
        let p = SurfacePoint {
            screen: None,
            route: Some((with_tooltip.attachment, 7)),
            point: Some([20, 25]),
            signed: Some([20, 25]),
            press: 80,
            contact: 80,
            ..Default::default()
        };
        let mut press = SelectionPress::start(p, Button::Left, true, &with_tooltip, now).unwrap();
        let up = SurfacePoint {
            route: Some((without_tooltip.attachment, 9)),
            ..p
        };
        assert!(press.observe(
            &Event::Button(up, Button::Left, false),
            &without_tooltip,
            now
        ));
        assert!(press.events(&without_tooltip, now).is_some());
    }
}
