//! Composition ownership is independent of local IMM message ordering.
use anyremote_ime_bridge::model::{Context, Operation, Preedit};
#[derive(Default, Clone)]
pub struct Session {
    pub remote: bool,
    pub epoch: u64,
    pub active: Option<(u64, u64)>,
    pub last_transaction: Option<u64>,
}
impl Session {
    pub fn start(&mut self, context: &Context, id: u64) -> Option<Operation> {
        if !context.supported || context.epoch == 0 || id == 0 || self.active.is_some() {
            return None;
        }
        self.remote = true;
        self.epoch = context.epoch;
        self.active = Some((id, 0));
        self.last_transaction = Some(id);
        Some(Operation::Begin {
            context: context.epoch,
            composition: id,
        })
    }
    pub fn update(&mut self, preedit: Preedit) -> Option<Operation> {
        preedit.validate().ok()?;
        let (id, serial) = self.active.as_mut()?;
        *serial = serial.checked_add(1)?;
        Some(Operation::Update {
            composition: *id,
            serial: *serial,
            preedit,
        })
    }
    pub fn commit(&mut self, text: Vec<u16>) -> Option<Operation> {
        anyremote_ime_bridge::model::validate_text(&text).ok()?;
        let (id, serial) = self.active?;
        let serial = serial.checked_add(1)?;
        self.active = None;
        Some(Operation::Commit {
            composition: id,
            serial,
            text,
        })
    }
    pub fn end(&mut self) -> Option<Operation> {
        self.remote = false;
        self.epoch = 0;
        self.last_transaction = None;
        self.active
            .take()
            .map(|(composition, _)| Operation::Abort { composition })
    }
    pub fn invalidated(&self, context: Option<&Context>) -> bool {
        if !self.remote {
            return false;
        }
        let Some(c) = context else { return true };
        if c.epoch != self.epoch || !c.supported {
            return true;
        }
        self.active
            .is_some_and(|(id, _)| c.terminal.as_ref().is_some_and(|t| t.composition == id))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_serial_or_invalid_text_keeps_composition_cancellable() {
        let mut s = Session {
            remote: true,
            epoch: 4,
            active: Some((9, u64::MAX)),
            last_transaction: Some(9),
        };
        assert!(s.commit(vec![65]).is_none());
        assert_eq!(s.active, Some((9, u64::MAX)));
        s.active = Some((9, 3));
        assert!(s.commit(vec![0xd800]).is_none());
        assert_eq!(s.active, Some((9, 3)));
        assert_eq!(s.end(), Some(Operation::Abort { composition: 9 }));
    }
    #[test]
    fn loss_of_capability_terminates_only_the_owned_transaction() {
        let mut s = Session::default();
        let mut c = Context {
            supported: true,
            epoch: 5,
            ..Default::default()
        };
        s.start(&c, 12).unwrap();
        assert!(s.invalidated(None));
        c.supported = false;
        assert!(s.invalidated(Some(&c)));
        assert_eq!(s.end(), Some(Operation::Abort { composition: 12 }));
        assert!(s.end().is_none());
        assert!(s.start(&c, 13).is_none());
    }
    #[test]
    fn commit_then_end_cannot_cancel_or_repeat_the_commit() {
        let mut s = Session::default();
        let c = Context {
            supported: true,
            epoch: 1,
            ..Default::default()
        };
        s.start(&c, 4).unwrap();
        let text = "你好😀".encode_utf16().collect();
        assert!(matches!(
            s.commit(text),
            Some(Operation::Commit {
                composition: 4,
                serial: 1,
                ..
            })
        ));
        assert!(s.end().is_none());
        assert!(s.commit(vec![65]).is_none());
    }
    #[test]
    fn partial_commit_begins_a_new_transaction_and_old_terminal_is_ignored() {
        let mut s = Session::default();
        let mut c = Context {
            supported: true,
            epoch: 1,
            ..Default::default()
        };
        s.start(&c, 4);
        s.commit(vec![65]);
        s.start(&c, 5);
        c.terminal = Some(anyremote_ime_bridge::model::Terminal {
            composition: 4,
            reason: "committed".into(),
        });
        assert!(!s.invalidated(Some(&c)));
        c.epoch = 2;
        assert!(s.invalidated(Some(&c)));
        assert!(matches!(s.end(), Some(Operation::Abort { composition: 5 })));
    }
}
