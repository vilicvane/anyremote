//! One in-flight attachment transition and one latest requested destination.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub id: u64,
    pub window: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Detach(u64),
    Attach(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Send(Step),
    Complete(Selection),
}

#[derive(Default)]
pub(crate) struct AttachmentSwitch {
    desired: Option<Selection>,
    flight: Option<(u64, Step)>,
}

impl AttachmentSwitch {
    pub fn select(&mut self, selection: Selection) -> Option<Selection> {
        self.desired.replace(selection)
    }

    pub fn desired(&self) -> Option<Selection> {
        self.desired
    }

    pub fn busy(&self) -> bool {
        self.desired.is_some() || self.flight.is_some()
    }

    /// `current` is the client's single authoritative (attachment, window).
    pub fn plan(&mut self, current: Option<(u64, u64)>) -> Option<Plan> {
        if self.flight.is_some() {
            return None;
        }
        let desired = self.desired?;
        if current.map(|(_, window)| window) == desired.window {
            self.desired = None;
            return Some(Plan::Complete(desired));
        }
        Some(Plan::Send(match current {
            Some((attachment, _)) => Step::Detach(attachment),
            None => Step::Attach(desired.window.expect("different from unattached")),
        }))
    }

    pub fn sent(&mut self, wire: u64, step: Step) {
        assert!(self.flight.is_none());
        self.flight = Some((wire, step));
    }

    pub fn confirmed(&mut self, wire: u64, step: Step) -> bool {
        if self.flight != Some((wire, step)) {
            return false;
        }
        self.flight = None;
        true
    }

    pub fn failed(&mut self, wire: u64) -> bool {
        if !self.flight.is_some_and(|(id, _)| id == wire) {
            return false;
        }
        self.flight = None;
        true
    }

    /// Stop user intent while retaining a wire operation until its terminal reply.
    pub fn cancel(&mut self) -> Option<Selection> {
        self.desired.take()
    }

    pub fn disconnected(&mut self) -> Option<Selection> {
        self.flight = None;
        self.cancel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choose(id: u64, window: u64) -> Selection {
        Selection {
            id,
            window: Some(window),
        }
    }

    #[test]
    fn switching_waits_for_matching_cleanup_confirmation_and_keeps_latest_choice() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 20));
        assert_eq!(
            state.plan(Some((100, 10))),
            Some(Plan::Send(Step::Detach(100)))
        );
        state.sent(9, Step::Detach(100));
        assert_eq!(state.select(choose(2, 30)), Some(choose(1, 20)));
        assert_eq!(state.select(choose(3, 40)), Some(choose(2, 30)));
        assert_eq!(state.desired(), Some(choose(3, 40)));
        assert!(!state.confirmed(0, Step::Detach(100)));
        assert!(!state.confirmed(9, Step::Detach(101)));
        assert_eq!(state.plan(None), None);
        assert!(state.confirmed(9, Step::Detach(100)));
        assert_eq!(state.plan(None), Some(Plan::Send(Step::Attach(40))));
    }

    #[test]
    fn selection_during_attach_waits_then_detaches_the_intermediate_target() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 10));
        state.sent(1, Step::Attach(10));
        state.select(choose(2, 20));
        assert_eq!(state.plan(None), None);
        assert!(state.confirmed(1, Step::Attach(10)));
        assert_eq!(
            state.plan(Some((100, 10))),
            Some(Plan::Send(Step::Detach(100)))
        );
        state.sent(2, Step::Detach(100));
        assert!(state.confirmed(2, Step::Detach(100)));
        assert_eq!(state.plan(None), Some(Plan::Send(Step::Attach(20))));
        state.sent(3, Step::Attach(20));
        assert!(state.confirmed(3, Step::Attach(20)));
        assert_eq!(
            state.plan(Some((200, 20))),
            Some(Plan::Complete(choose(2, 20)))
        );
        assert!(!state.busy());
    }

    #[test]
    fn failure_and_disconnect_do_not_resume_cancelled_intent() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 20));
        state.sent(8, Step::Detach(100));
        assert_eq!(state.cancel(), Some(choose(1, 20)));
        assert!(state.busy());
        assert!(!state.failed(7));
        assert!(state.failed(8));
        assert_eq!(state.plan(None), None);
        state.select(choose(2, 30));
        state.sent(9, Step::Attach(30));
        assert_eq!(state.disconnected(), Some(choose(2, 30)));
        assert!(!state.confirmed(9, Step::Attach(30)));
        assert!(!state.busy());
    }

    #[test]
    fn reselecting_current_window_is_a_noop_but_cannot_cancel_a_sent_detach() {
        let mut state = AttachmentSwitch::default();
        state.select(choose(1, 10));
        assert_eq!(
            state.plan(Some((100, 10))),
            Some(Plan::Complete(choose(1, 10)))
        );
        state.select(choose(2, 20));
        state.sent(9, Step::Detach(100));
        state.select(choose(3, 10));
        assert_eq!(state.plan(Some((100, 10))), None);
        assert!(state.confirmed(9, Step::Detach(100)));
        assert_eq!(state.plan(None), Some(Plan::Send(Step::Attach(10))));
    }
}
