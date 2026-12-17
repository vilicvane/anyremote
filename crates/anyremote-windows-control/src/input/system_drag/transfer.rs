//! Mouse capture handoff from an input site that provides no accessibility
//! drag events. The live source receipt is committed only after SendInput.
use super::{PointerOrigin, witness::Event};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone)]
pub(in crate::input) struct Motion {
    pub(super) origin: PointerOrigin,
    pub(super) tick: u32,
    pub(super) hwnd: usize,
}

#[derive(Default)]
pub(super) struct Transfer {
    motion: Option<Motion>,
    chain: Chain,
}

impl Transfer {
    pub(super) fn record_motion(&mut self, motion: Motion) {
        self.motion = Some(motion);
    }

    pub(super) fn event(&mut self, event: Event, boundary: u32, receiver: usize) {
        if let Some(motion) = &self.motion {
            self.chain.event(
                event,
                boundary,
                motion.hwnd,
                motion.origin.thread_id(),
                receiver,
            );
        } else if matches!(
            event.kind,
            EVENT_SYSTEM_CAPTURESTART
                | EVENT_SYSTEM_CAPTUREEND
                | EVENT_SYSTEM_FOREGROUND
                | EVENT_SYSTEM_DESKTOPSWITCH
        ) && event.hwnd != receiver
        {
            self.chain.ambiguous = true;
        }
    }

    pub(super) fn witnessed(&self, capture: Event) -> bool {
        self.motion.as_ref().is_some_and(|motion| {
            self.chain.spans(motion.tick, capture.time)
                && motion
                    .origin
                    .validate_hit()
                    .is_ok_and(|h| h.0 as usize == motion.hwnd)
        })
    }

    pub(super) fn direct_handoff(&self) -> bool {
        self.motion.is_none()
            && !self.chain.ambiguous
            && self.chain.start.is_none()
            && self.chain.end.is_none()
    }
}

#[derive(Default)]
struct Chain {
    start: Option<u32>,
    end: Option<u32>,
    ambiguous: bool,
}

impl Chain {
    fn event(&mut self, event: Event, boundary: u32, source: usize, thread: u32, receiver: usize) {
        use super::witness::not_before;
        match event.kind {
            EVENT_SYSTEM_CAPTURESTART | EVENT_SYSTEM_CAPTUREEND if event.hwnd != receiver => {
                if event.object != OBJID_WINDOW.0
                    || event.child != 0
                    || event.hwnd != source
                    || event.thread != thread
                    || !not_before(event.time, boundary)
                {
                    self.ambiguous = true;
                } else if event.kind == EVENT_SYSTEM_CAPTURESTART {
                    self.ambiguous |= self.start.replace(event.time).is_some();
                } else {
                    self.ambiguous |= self.end.replace(event.time).is_some();
                }
            }
            EVENT_OBJECT_DESTROY if event.hwnd == source => self.ambiguous = true,
            EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH => self.ambiguous = true,
            _ => {}
        }
    }

    fn spans(&self, motion: u32, receiver_start: u32) -> bool {
        use super::witness::not_before;
        !self.ambiguous
            && self.start.zip(self.end).is_some_and(|(start, end)| {
                not_before(motion, start)
                    && not_before(end, motion)
                    && not_before(receiver_start, end)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(kind: u32, hwnd: usize, thread: u32, time: u32) -> Event {
        Event {
            kind,
            hwnd,
            thread,
            time,
            object: 0,
            child: 0,
        }
    }

    fn events(chain: &mut Chain, start: u32, end: u32, boundary: u32) {
        chain.event(
            capture(EVENT_SYSTEM_CAPTURESTART, 12, 3, start),
            boundary,
            12,
            3,
            24,
        );
        chain.event(
            capture(EVENT_SYSTEM_CAPTUREEND, 12, 3, end),
            boundary,
            12,
            3,
            24,
        );
    }

    #[test]
    fn xaml_capture_brackets_submitted_motion_before_broker_takes_over() {
        let mut chain = Chain::default();
        events(&mut chain, 52486796, 52487015, 52486790);
        assert!(chain.spans(52487000, 52487171));
        assert!(!chain.spans(52487016, 52487171));
        assert!(!chain.spans(52486795, 52487171));
        assert!(!chain.spans(52487000, 52487014));
        let mut wrapped = Chain::default();
        events(&mut wrapped, u32::MAX - 2, 1, u32::MAX - 2);
        assert!(wrapped.spans(0, 2));
    }

    #[test]
    fn foreign_parallel_or_replaced_source_cannot_supply_capture_proof() {
        for extra in [
            capture(EVENT_SYSTEM_CAPTURESTART, 99, 45, 111),
            capture(EVENT_SYSTEM_CAPTUREEND, 12, 31, 111),
            capture(EVENT_SYSTEM_CAPTURESTART, 12, 3, 105),
            capture(EVENT_SYSTEM_CAPTURESTART, 12, 3, 97),
            capture(EVENT_OBJECT_DESTROY, 12, 3, 111),
            capture(EVENT_SYSTEM_FOREGROUND, 99, 31, 111),
            capture(EVENT_SYSTEM_DESKTOPSWITCH, 0, 0, 111),
        ] {
            let mut chain = Chain::default();
            events(&mut chain, 103, 116, 100);
            chain.event(extra, 100, 12, 3, 24);
            assert!(!chain.spans(110, 120), "{extra:?}");
        }
        let mut missing = Chain::default();
        missing.event(capture(EVENT_SYSTEM_CAPTUREEND, 12, 3, 116), 100, 12, 3, 24);
        assert!(!missing.spans(110, 120));
    }

    #[test]
    fn direct_handoff_rejects_any_unrecorded_capture_or_focus_transition() {
        let mut clean = Transfer::default();
        clean.event(capture(EVENT_SYSTEM_CAPTURESTART, 24, 3, 120), 100, 24);
        assert!(clean.direct_handoff());

        for interfering in [
            capture(EVENT_SYSTEM_CAPTURESTART, 12, 3, 105),
            capture(EVENT_SYSTEM_CAPTUREEND, 12, 3, 110),
            capture(EVENT_SYSTEM_FOREGROUND, 99, 31, 111),
            capture(EVENT_SYSTEM_DESKTOPSWITCH, 0, 0, 111),
        ] {
            let mut t = Transfer::default();
            t.event(interfering, 100, 24);
            assert!(!t.direct_handoff(), "{interfering:?}");
        }
    }
}
