use crate::{Error, Terminal};

/// Confirmed native composition ownership. One operation is checked before the
/// native edit and recorded with [`Self::applied`] only after success. Failed
/// edits/cancellation leave ownership intact for explicit native recovery.
///
/// This value does not serialize edit sessions or provide an asynchronous lock.
/// The native owner must serialize access and fence callbacks by its lease and
/// context generation. Construct a fresh value only for a fresh native lease.
#[derive(Debug, Default)]
pub struct Transactions {
    highest: u64,
    active: Option<(u64, u64)>,
    terminal: Option<Terminal>,
}
impl Transactions {
    /// Highest composition ID ever accepted in this lease, including ended ones.
    pub fn highest(&self) -> u64 {
        self.highest
    }
    /// Active composition and its last confirmed operation sequence.
    pub fn active(&self) -> Option<(u64, u64)> {
        self.active
    }
    /// Most recently confirmed terminal transaction.
    pub fn terminal(&self) -> Option<&Terminal> {
        self.terminal.as_ref()
    }

    /// Reserve a monotonically increasing ID after native Begin succeeds.
    pub fn begin(&mut self, id: u64) -> Result<(), Error> {
        self.check_new(id)?;
        self.highest = id;
        self.active = Some((id, 0));
        Ok(())
    }
    /// Check a new Begin or Insert identity without changing ownership.
    pub fn check_new(&self, id: u64) -> Result<(), Error> {
        if id == 0 {
            return Err(Error::InvalidIdentity);
        }
        if id <= self.highest {
            return Err(Error::StaleComposition);
        }
        if self.active.is_some() {
            return Err(Error::Busy);
        }
        Ok(())
    }
    /// Record a successful one-shot insertion. A failed/unknown insertion must
    /// be handled by the native lease; never retry an unknown operation.
    pub fn inserted(&mut self, id: u64) -> Result<(), Error> {
        self.begin(id)?;
        self.end("inserted")
    }
    /// Check exact ownership and the next consecutive, nonzero sequence.
    pub fn check(&self, id: u64, serial: u64) -> Result<(), Error> {
        let Some((_, last)) = self.active.filter(|(current, _)| *current == id) else {
            return Err(Error::StaleComposition);
        };
        if last.checked_add(1) != Some(serial) {
            return Err(Error::InvalidSequence);
        }
        Ok(())
    }
    /// Record an edit only after its native success. Invalid transitions leave
    /// the previous ownership and sequence unchanged.
    pub fn applied(&mut self, id: u64, serial: u64) -> Result<(), Error> {
        self.check(id, serial)?;
        self.active = Some((id, serial));
        Ok(())
    }
    /// Finish only after native commit/cancellation confirms the range is no
    /// longer owned. A failed cleanup must not call this method.
    pub fn end(&mut self, reason: &str) -> Result<(), Error> {
        if reason.len() > 256 {
            return Err(Error::LimitExceeded);
        }
        if let Some((composition, _)) = self.active.take() {
            self.terminal = Some(Terminal {
                composition,
                reason: reason.into(),
            });
        }
        Ok(())
    }
}
