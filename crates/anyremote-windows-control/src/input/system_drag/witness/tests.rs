use super::*;

fn event(kind: u32, hwnd: usize, time: u32) -> Event {
    Event {
        kind,
        hwnd,
        object: OBJID_WINDOW.0,
        child: 0,
        thread: 1288,
        time,
    }
}

fn active() -> Model {
    let mut model = Model::default();
    model.event(event(EVENT_OBJECT_DRAGSTART, 11, 110), 100, 20);
    model.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 111), 100, 20);
    model.event(event(EVENT_OBJECT_DRAGENTER, 11, 112), 100, 20);
    assert_eq!(model.observe(), Observation::InTarget);
    model
}

#[test]
fn real_terminal_event_order_requires_source_target_and_receiver() {
    // Native ID4 1.24.11911.0, native-drag-signals-02: actual WinEvent ticks,
    // without using Terminal classes/process names as production predicates.
    let boundary = 407509875;
    let mut model = Model::default();
    model.event(
        event(EVENT_SYSTEM_CAPTURESTART, 1705302, 407509890),
        boundary,
        4457910,
    );
    model.event(
        event(EVENT_SYSTEM_CAPTUREEND, 1705302, 407509984),
        boundary,
        4457910,
    );
    assert_eq!(model.observe(), Observation::Pending);
    model.event(
        event(EVENT_OBJECT_DRAGSTART, 1705302, 407510000),
        boundary,
        4457910,
    );
    assert_eq!(model.observe(), Observation::Pending);
    model.event(
        event(EVENT_SYSTEM_CAPTURESTART, 4457910, 407510093),
        boundary,
        4457910,
    );
    assert_eq!(model.observe(), Observation::SourceCaptured);
    model.event(
        event(EVENT_OBJECT_DRAGENTER, 1705302, 407510156),
        boundary,
        4457910,
    );
    assert_eq!(model.observe(), Observation::InTarget);
    model.event(
        event(EVENT_SYSTEM_CAPTUREEND, 4457910, 407511203),
        boundary,
        4457910,
    );
    model.event(
        event(EVENT_OBJECT_DRAGCOMPLETE, 1705302, 407511250),
        boundary,
        4457910,
    );
    model.event(
        event(EVENT_OBJECT_DRAGDROPPED, 1705302, 407511265),
        boundary,
        4457910,
    );
    assert_eq!(model.observe(), Observation::Ended);
}

#[test]
fn source_and_destination_are_required_even_with_live_capture() {
    let mut model = Model::default();
    model.event(event(EVENT_OBJECT_DRAGSTART, 11, 110), 100, 20);
    model.event(event(EVENT_OBJECT_DRAGENTER, 11, 111), 100, 20);
    assert_eq!(model.observe(), Observation::Pending);
    model.event(event(EVENT_SYSTEM_CAPTURESTART, 99, 112), 100, 20);
    assert_eq!(model.observe(), Observation::Pending);
    model.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 113), 100, 20);
    assert_eq!(model.observe(), Observation::InTarget);
}

#[test]
fn old_ambiguous_or_second_start_never_becomes_valid() {
    for time in [0, 99, 100, 100u32.wrapping_add(1 << 31)] {
        let mut model = Model::default();
        model.event(event(EVENT_OBJECT_DRAGSTART, 11, time), 100, 20);
        model.event(event(EVENT_OBJECT_DRAGSTART, 11, 110), 100, 20);
        assert_eq!(model.observe(), Observation::Invalid);
    }
    let mut model = active();
    model.event(event(EVENT_OBJECT_DRAGSTART, 11, 115), 100, 20);
    assert_eq!(model.observe(), Observation::Invalid);
}

#[test]
fn tick_wrap_and_cross_thread_capture_delivery_keep_generation_order() {
    let mut model = Model::default();
    model.event(event(EVENT_OBJECT_DRAGSTART, 11, 1), u32::MAX - 3, 20);
    model.event(event(EVENT_OBJECT_DRAGENTER, 11, 2), u32::MAX - 3, 20);
    model.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 3), u32::MAX - 3, 20);
    assert_eq!(model.observe(), Observation::InTarget);
    let mut delayed = Model::default();
    delayed.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 112), 100, 20);
    assert_eq!(delayed.observe(), Observation::Pending);
    delayed.event(event(EVENT_OBJECT_DRAGSTART, 11, 110), 100, 20);
    delayed.event(event(EVENT_OBJECT_DRAGENTER, 11, 113), 100, 20);
    assert_eq!(delayed.observe(), Observation::InTarget);
    let mut earlier = Model::default();
    earlier.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 110), 100, 20);
    earlier.event(event(EVENT_OBJECT_DRAGSTART, 11, 112), 100, 20);
    assert_eq!(earlier.observe(), Observation::Invalid);
    let mut enter = Model::default();
    enter.event(event(EVENT_OBJECT_DRAGENTER, 11, 110), 100, 20);
    assert_eq!(enter.observe(), Observation::Invalid);
    let mut repeat = active();
    repeat.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 115), 100, 20);
    assert_eq!(repeat.observe(), Observation::Invalid);
}

#[test]
fn leaving_requires_new_enter_and_native_end_cannot_revive() {
    let mut model = active();
    model.event(event(EVENT_OBJECT_DRAGLEAVE, 11, 113), 100, 20);
    assert_eq!(model.observe(), Observation::SourceCaptured);
    model.event(event(EVENT_OBJECT_DRAGENTER, 11, 114), 100, 20);
    assert_eq!(model.observe(), Observation::InTarget);
    for end in [
        EVENT_OBJECT_DRAGCANCEL,
        EVENT_OBJECT_DRAGCOMPLETE,
        EVENT_OBJECT_DRAGDROPPED,
    ] {
        let mut model = active();
        model.event(event(end, 11, 115), 100, 20);
        assert_eq!(model.observe(), Observation::Ended);
        model.event(event(EVENT_OBJECT_DRAGSTART, 11, 116), 100, 20);
        model.event(event(EVENT_OBJECT_DRAGENTER, 11, 117), 100, 20);
        assert_eq!(model.observe(), Observation::Invalid);
    }
}

#[test]
fn changing_foreground_or_desktop_permanently_invalidates() {
    for kind in [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_DESKTOPSWITCH] {
        let mut model = active();
        model.event(event(kind, 99, 115), 100, 20);
        assert_eq!(model.observe(), Observation::Invalid);
    }
}

#[test]
fn a_replaced_or_destroyed_capture_cannot_resume_the_press() {
    for (kind, window, expected) in [
        (EVENT_OBJECT_DESTROY, 20, Observation::Ended),
        (EVENT_SYSTEM_CAPTUREEND, 20, Observation::Ended),
        (EVENT_SYSTEM_CAPTURESTART, 21, Observation::Invalid),
    ] {
        let mut model = active();
        model.event(event(kind, window, 116), 100, 20);
        assert_eq!(model.observe(), expected);
        model.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 117), 100, 20);
        assert_eq!(model.observe(), Observation::Invalid);
    }
    let mut model = active();
    model.event(event(EVENT_SYSTEM_CAPTURESTART, 11, 109), 100, 20);
    assert_eq!(model.observe(), Observation::InTarget);
}

#[test]
fn only_a_candidate_capture_destroy_is_buffered_before_binding() {
    let registry = Registry::default();
    let armed = registry.arm(10, 1288, false).unwrap();
    assert!(!registry.record(event(EVENT_OBJECT_DESTROY, 99, 107)));
    assert!(registry.record(event(EVENT_SYSTEM_CAPTURESTART, 20, 110)));
    let mut child = event(EVENT_OBJECT_DESTROY, 20, 111);
    child.object = OBJID_CLIENT.0;
    assert!(!registry.record(child));
    assert!(registry.record(event(EVENT_OBJECT_DESTROY, 20, 112)));
    assert_eq!(armed.inbox.lock().unwrap().len, 2);
}

#[test]
fn registry_is_single_slot_bounded_and_unarmed_is_idle() {
    let registry = Registry::default();
    assert!(!registry.record(event(EVENT_OBJECT_DRAGSTART, 11, 110)));
    let armed = registry.arm(10, 1288, false).unwrap();
    assert!(matches!(
        registry.arm(10, 1288, false),
        Err(Error::ControllerBusy)
    ));
    let mut other = event(EVENT_OBJECT_DRAGENTER, 11, 110);
    other.thread = 99;
    // A different thread claiming the drop target contradicts release over
    // the source, even if it shares the same signed system capture window.
    assert!(registry.record(other));
    assert!(!registry.record(event(EVENT_SYSTEM_FOREGROUND, 10, 110)));
    for time in 101..=134 {
        assert!(registry.record(event(EVENT_OBJECT_DRAGENTER, 11, time)));
    }
    let inbox = armed.inbox.lock().unwrap();
    assert_eq!(inbox.len, CAPACITY);
    assert!(inbox.overflow);
    drop(inbox);
    drop(armed);
    assert!(registry.arm(10, 1288, false).is_ok());
}

#[test]
fn artwork_follows_one_source_across_target_transitions() {
    let registry = Registry::default();
    let armed = registry.arm(10, 1288, true).unwrap();
    for i in 0..40 {
        let mut enter = event(EVENT_OBJECT_DRAGENTER, 25, 110 + 2 * i);
        enter.thread = if i % 2 == 0 { 1288 } else { 990 };
        assert!(!registry.record(enter));
        assert!(!registry.record(Event {
            kind: EVENT_OBJECT_DRAGLEAVE,
            ..enter
        }));
    }
    assert!(registry.record(event(EVENT_OBJECT_DRAGCANCEL, 10, 200)));
    let inbox = armed.inbox.lock().unwrap();
    assert!(!inbox.overflow);
    assert_eq!(inbox.len, 1);
}

#[test]
fn a_concurrent_drag_source_is_visible_to_the_original_press() {
    let registry = Registry::default();
    let armed = registry.arm(10, 1288, false).unwrap();
    let mut other = event(EVENT_OBJECT_DRAGSTART, 99, 110);
    other.thread = 7788;
    assert!(registry.record(other));
    let inbox = armed.inbox.lock().unwrap();
    assert_eq!(inbox.events[0].unwrap().thread, 7788);
    assert_ne!(other.thread, armed.thread);
}

#[test]
fn disarm_does_not_let_late_callback_buffer_own_the_next_press() {
    let registry = Registry::default();
    let old = registry.arm(10, 1288, false).unwrap();
    registry.disarm(&old);
    let new = registry.arm(10, 1288, false).unwrap();
    registry.disarm(&old);
    assert!(registry.record(event(EVENT_OBJECT_DRAGSTART, 11, 110)));
    assert_eq!(old.inbox.lock().unwrap().len, 0);
    assert_eq!(new.inbox.lock().unwrap().len, 1);
    for kind in [
        EVENT_OBJECT_DRAGSTART,
        EVENT_OBJECT_DRAGENTER,
        EVENT_OBJECT_DRAGLEAVE,
        EVENT_OBJECT_DRAGCANCEL,
        EVENT_OBJECT_DRAGCOMPLETE,
        EVENT_OBJECT_DRAGDROPPED,
    ] {
        assert!(crate::watch::event_scope(kind, 10, OBJID_WINDOW.0, 0).is_none());
    }
}

mod native;

#[test]
fn a_second_subscription_can_confirm_only_the_exact_boundary_start() {
    let start = event(EVENT_OBJECT_DRAGSTART, 11, 100);
    let mut model = Model {
        confirmed_start: Some(start),
        ..Default::default()
    };
    for wrong in [
        Event { hwnd: 12, ..start },
        Event { thread: 9, ..start },
        Event { object: 3, ..start },
        Event { child: 2, ..start },
        Event { time: 99, ..start },
        Event {
            kind: EVENT_SYSTEM_CAPTURESTART,
            ..start
        },
        Event {
            kind: EVENT_OBJECT_DRAGENTER,
            ..start
        },
    ] {
        assert!(!model.fresh(wrong, 100));
    }
    model.event(start, 100, 20);
    assert_eq!(model.observe(), Observation::Pending);
    model.event(event(EVENT_SYSTEM_CAPTURESTART, 20, 101), 100, 20);
    assert_eq!(model.observe(), Observation::SourceCaptured);
    model.event(event(EVENT_OBJECT_DRAGENTER, 11, 102), 100, 20);
    assert_eq!(model.observe(), Observation::InTarget);
    model.event(start, 100, 20);
    assert_eq!(model.observe(), Observation::Invalid);
}

#[test]
fn late_confirmation_cannot_revive_a_retired_or_invalid_press() {
    use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
    let registry = Registry::default();
    let start = event(EVENT_OBJECT_DRAGSTART, 10, 100);
    let old_hook = HWINEVENTHOOK(42 as _);
    let new_hook = HWINEVENTHOOK(43 as _);
    let old = registry.arm(10, 1288, false).unwrap();
    assert!(!registry.confirm_start(old_hook, start));
    old.submitted.set(100).unwrap();
    old.start_hook
        .store(42, std::sync::atomic::Ordering::Release);
    assert!(registry.confirm_start(old_hook, start));
    registry.disarm(&old);
    let new = registry.arm(10, 1288, false).unwrap();
    new.submitted.set(101).unwrap();
    new.start_hook
        .store(43, std::sync::atomic::Ordering::Release);
    assert!(!registry.confirm_start(old_hook, start));
    assert!(!registry.confirm_start(new_hook, start));
    let mut model = Model::default();
    model.event(start, 100, 20);
    model.confirmed_start = Some(start);
    model.event(start, 100, 20);
    assert_eq!(model.observe(), Observation::Invalid);
}
