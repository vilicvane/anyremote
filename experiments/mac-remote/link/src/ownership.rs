//! Client-side intent only. Native epochs and generation remain authoritative.
#[derive(Default)]
pub struct Ownership {
    pub generation: Option<u64>,
    pub epoch: Option<u64>,
    pending: Option<u64>,
    accept_pending: bool,
}

impl Ownership {
    pub fn observe(&mut self, generation: u64) {
        if self.generation.is_some_and(|old| old != generation) {
            self.revoke();
        }
        self.generation = Some(generation);
    }
    pub fn can_claim(&self) -> bool {
        self.generation.is_some() && self.epoch.is_none() && self.pending.is_none()
    }
    pub fn begin_claim(&mut self) -> Option<u64> {
        if !self.can_claim() {
            return None;
        }
        self.pending = self.generation;
        self.accept_pending = true;
        self.generation
    }
    /// False means a successful late claim must immediately be released.
    pub fn claim_reply(&mut self, epoch: u64) -> bool {
        let accepted =
            self.accept_pending && self.pending.is_some() && self.pending == self.generation;
        self.pending = None;
        self.accept_pending = false;
        if accepted {
            self.epoch = Some(epoch);
        }
        accepted
    }
    pub fn claim_failed(&mut self) {
        self.pending = None;
        self.accept_pending = false;
    }
    pub fn revoke(&mut self) {
        self.epoch = None;
        self.accept_pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::Ownership;
    #[test]
    fn late_claim_cannot_reclaim_after_focus_loss_or_local_takeover() {
        let mut owner = Ownership::default();
        assert_eq!(owner.begin_claim(), None);
        owner.observe(4);
        assert_eq!(owner.begin_claim(), Some(4));
        assert_eq!(owner.begin_claim(), None);
        owner.revoke();
        assert!(!owner.claim_reply(10));
        assert_eq!(owner.epoch, None);
        assert_eq!(owner.begin_claim(), Some(4));
        owner.observe(5);
        assert!(!owner.claim_reply(11));
        assert_eq!(owner.begin_claim(), Some(5));
        assert!(owner.claim_reply(12));
        assert_eq!(owner.epoch, Some(12));
        owner.observe(6);
        assert_eq!(owner.epoch, None);
        assert!(owner.can_claim());
    }
}
