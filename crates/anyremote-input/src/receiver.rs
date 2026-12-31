//! Receiver-side keyboard ownership, independent of an OS or wire protocol.

use crate::{Error, KeyIdentity, KeyboardEvent, KeyboardState, validate_key_identity};
use std::{error, fmt};

/// Injection into one fixed target and its original session/desktop.
///
/// The backend must keep its target identity stable for its lifetime. Validate
/// the target's native lifetime and input eligibility in `ensure_target`.
/// Cleanup must remain possible after that window closes or loses focus:
/// `ensure_release` checks access to the original session/desktop instead.
/// Native validation and injection can still race; this trait does not provide
/// an atomic OS target or prevent another input source from pressing a key.
pub trait KeyboardBackend {
    /// A native validation or injection error, retaining platform diagnostics.
    type Error;

    /// Confirms that the fixed target can currently receive new input. `owned`
    /// contains only DOWNs actually accepted so far, allowing the backend to
    /// reject foreign held modifiers without keeping a second ownership model.
    /// These original identities remain unchanged when the keyboard layout does.
    fn ensure_target(&self, owned: &[KeyIdentity]) -> Result<(), Self::Error>;

    /// Confirms that an ordinary UP for an already owned key can be sent.
    /// The default retains fixed-target eligibility. A whole-desktop backend
    /// may use `ensure_release` instead, because the matching DOWN can close a
    /// menu or change foreground before its UP arrives. This is never called
    /// for a new DOWN, repeat, reset or unowned release.
    fn ensure_owned_up(&self, owned: &[KeyIdentity]) -> Result<(), Self::Error> {
        self.ensure_target(owned)
    }

    /// Confirms that owned releases can be sent in the original input context.
    fn ensure_release(&self) -> Result<(), Self::Error>;

    /// Maps the key through the target's layout to a native virtual-key code in
    /// `1..=0xfe`. The receiver saves this code with the first accepted DOWN.
    fn key_code(&self, key: KeyIdentity) -> Result<u16, Self::Error>;

    /// Queries whether that native key is already down outside this receiver.
    fn is_down(&self, key_code: u16) -> Result<bool, Self::Error>;

    /// Inserts one key transition, repeated `repeat_count` times, returning the
    /// exact accepted prefix count. UP always has count one. The count must not
    /// exceed the request. `Err` must mean that no transition was inserted;
    /// partially successful calls return `Ok(accepted)` instead. Unknown remote
    /// outcomes cannot satisfy this contract and must not be blindly retried.
    fn insert(
        &mut self,
        key: KeyIdentity,
        down: bool,
        repeat_count: u16,
    ) -> Result<u16, Self::Error>;

    /// Optionally injects a harmless unassigned key transition immediately
    /// before releasing held `Alt` or `Win` modifiers during interrupted
    /// cleanup (`release_all`), preventing target apps and the OS shell from
    /// interpreting an aborted hold (e.g. `Alt+Tab` focus loss) as a solo
    /// `Alt` menu/KeyTip tap or solo `Win` Start Menu tap.
    fn mask_modifier_release(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn is_menu_or_shell_modifier(virtual_key: u16) -> bool {
    // VK_MENU (0x12), VK_LWIN (0x5B), VK_RWIN (0x5C), VK_LMENU (0xA4), VK_RMENU (0xA5).
    matches!(virtual_key, 0x12 | 0x5B | 0x5C | 0xA4 | 0xA5)
}

/// A rejected batch, unsafe transition, or incomplete native operation.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReceiveFailure<E> {
    /// An already consumed sequence or older ownership epoch was ignored.
    StaleBatch,
    /// Ordinary batches must follow the previous consumed sequence exactly.
    OutOfOrder {
        /// Next required ordinary-batch sequence.
        expected: u64,
        /// Received sequence.
        received: u64,
    },
    /// The batch or a raw transition was invalid.
    InvalidEvent(Error),
    /// A standalone reset with a newer epoch must succeed before typing.
    ResetRequired,
    /// The target layout returned an invalid native virtual-key code.
    InvalidKeyCode(u16),
    /// A native key is held outside this receiver, or another owned identity
    /// already maps to it. No new DOWN was inserted for that identity.
    KeyAlreadyHeld(u16),
    /// Only a known prefix was inserted. Remaining transitions are not replayed.
    PartialInsertion {
        /// Requested transition count.
        expected: u16,
        /// Exact accepted prefix count.
        inserted: u16,
    },
    /// The backend violated its contract by reporting more than requested.
    InvalidAcceptance {
        /// Requested transition count.
        expected: u16,
        /// Invalid reported count.
        inserted: u16,
    },
    /// A backend check failed or an injection accepted no transitions.
    Backend(E),
}

impl<E: fmt::Display> fmt::Display for ReceiveFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleBatch => f.write_str("stale keyboard batch ignored"),
            Self::OutOfOrder { expected, received } => {
                write!(
                    f,
                    "expected keyboard sequence {expected}, received {received}"
                )
            }
            Self::InvalidEvent(error) => write!(f, "invalid keyboard event: {error}"),
            Self::ResetRequired => f.write_str("a newer keyboard reset is required"),
            Self::InvalidKeyCode(code) => write!(f, "invalid native key code {code}"),
            Self::KeyAlreadyHeld(code) => write!(f, "native key {code} is already held"),
            Self::PartialInsertion { expected, inserted } => {
                write!(
                    f,
                    "only {inserted}/{expected} key transitions were inserted"
                )
            }
            Self::InvalidAcceptance { expected, inserted } => {
                write!(
                    f,
                    "backend reported {inserted} transitions for {expected} requested"
                )
            }
            Self::Backend(error) => error.fmt(f),
        }
    }
}

impl<E: error::Error + 'static> error::Error for ReceiveFailure<E> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::InvalidEvent(error) => Some(error),
            Self::Backend(error) => Some(error),
            _ => None,
        }
    }
}

/// A batch failure and, separately, its attempted ownership cleanup failure.
///
/// Obtain the resulting acknowledgment state from [`KeyboardReceiver::state`].
/// A stale batch does not clean up or invalidate newer ownership; every other
/// failure leaves the receiver unsynchronized, even if cleanup succeeded.
#[derive(Debug, PartialEq, Eq)]
pub struct ReceiveError<E> {
    /// Original reason that the batch could not complete.
    pub cause: ReceiveFailure<E>,
    /// First failure while releasing owned keys after the original failure.
    pub cleanup: Option<ReceiveFailure<E>>,
}

impl<E: fmt::Display> fmt::Display for ReceiveError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)?;
        if let Some(error) = &self.cleanup {
            write!(f, "; keyboard cleanup failed: {error}")?;
        }
        Ok(())
    }
}

impl<E: error::Error + 'static> error::Error for ReceiveError<E> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Clone, Copy)]
struct OwnedKey {
    key: KeyIdentity,
    code: u16,
}

/// Receives ordered keyboard batches using one fixed native backend.
///
/// Echo each request's sequence with [`Self::state`] after processing it, even
/// on error. The sender's existing acknowledgment checks the actual ownership.
/// Only a successful standalone reset establishes synchronization. A newer reset
/// may skip sequence numbers discarded by the sender; ordinary batches may not.
///
/// Call [`Self::release_all`] on focus/target changes and disconnect. Keep this
/// receiver alive while releases remain pending; retry cleanup only when its
/// original input context permits it. Establish a replacement receiver only
/// after cleanup succeeds, and require a fresh sender reset/acknowledgment.
/// Window lifetimes and connection identity are host responsibilities and must
/// be checked separately from these per-connection sequences and epochs.
/// Dropping this value does not inject releases.
pub struct KeyboardReceiver<B: KeyboardBackend> {
    backend: B,
    sequence: u64,
    epoch: u64,
    synchronized: bool,
    owned: Vec<OwnedKey>,
}

impl<B: KeyboardBackend> KeyboardReceiver<B> {
    /// Starts unsynchronized with no owned keys or consumed batches.
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            sequence: 0,
            epoch: 0,
            synchronized: false,
            owned: Vec::new(),
        }
    }

    /// Borrows the fixed backend for diagnostics, without permitting replacement.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Actual injected ownership, including releases still pending after errors.
    pub fn state(&self) -> KeyboardState {
        KeyboardState {
            epoch: self.epoch,
            synchronized: self.synchronized,
            pressed: self.owned.iter().map(|owned| owned.key).collect(),
        }
    }

    /// Processes 1..=256 events without replaying any accepted transition.
    ///
    /// A reset must be the sole event and increase the epoch. It consumes that
    /// epoch even when cleanup or target validation fails. All ordinary events
    /// are validated against a simulated ownership state before any are injected.
    /// Native target eligibility is checked again before each DOWN/repeat;
    /// owned UPs use [`KeyboardBackend::ensure_owned_up`].
    pub fn apply(
        &mut self,
        sequence: u64,
        events: &[KeyboardEvent],
    ) -> Result<KeyboardState, ReceiveError<B::Error>> {
        if sequence != 0 && sequence <= self.sequence {
            return Err(stale());
        }
        if !events.is_empty()
            && events.iter().all(|event| match event {
                KeyboardEvent::KeyboardReset { epoch } => *epoch <= self.epoch,
                KeyboardEvent::KeyEvent { epoch, .. } => *epoch < self.epoch,
            })
        {
            return Err(stale());
        }
        if sequence == 0 {
            return Err(self.fail(ReceiveFailure::InvalidEvent(Error::InvalidTransition)));
        }
        if let [KeyboardEvent::KeyboardReset { epoch }] = events {
            self.sequence = sequence;
            self.epoch = *epoch;
            if let Err(cause) = self.release_all() {
                return Err(ReceiveError {
                    cause,
                    cleanup: None,
                });
            }
            if let Err(error) = self.backend.ensure_target(&[]) {
                return Err(ReceiveError {
                    cause: ReceiveFailure::Backend(error),
                    cleanup: None,
                });
            }
            self.synchronized = true;
            return Ok(self.state());
        }

        // Stale sequences already returned above, so this cannot overflow.
        let expected = self.sequence + 1;
        self.sequence = sequence;
        if sequence != expected {
            return Err(self.fail(ReceiveFailure::OutOfOrder {
                expected,
                received: sequence,
            }));
        }
        if let Err(cause) = self.validate(events) {
            return Err(self.fail(cause));
        }
        for event in events {
            if let KeyboardEvent::KeyEvent {
                key,
                down,
                repeat_count,
                ..
            } = *event
                && let Err(cause) = self.transition(key, down, repeat_count)
            {
                return Err(self.fail(cause));
            }
        }
        Ok(self.state())
    }

    /// Disables forwarding and attempts every owned UP in reverse press order.
    ///
    /// Returns the first failure. Only successful releases remove ownership;
    /// subsequent calls retry the remaining releases without replaying DOWNs.
    /// Original key identities are retained across layout changes. Native target
    /// focus or existence is not required, but release access is checked for
    /// every key. Success does not synchronize the receiver: a reset is required.
    pub fn release_all(&mut self) -> Result<(), ReceiveFailure<B::Error>> {
        self.synchronized = false;
        let mut first = None;
        let mut masked = false;
        let needs_mask = self
            .owned
            .iter()
            .any(|owned| is_menu_or_shell_modifier(owned.key.virtual_key));
        for index in (0..self.owned.len()).rev() {
            let result = self
                .backend
                .ensure_release()
                .map_err(ReceiveFailure::Backend)
                .and_then(|()| {
                    if needs_mask && !masked {
                        masked = true;
                        let _ = self.backend.mask_modifier_release();
                    }
                    self.backend
                        .insert(self.owned[index].key, false, 1)
                        .map_err(ReceiveFailure::Backend)
                })
                .and_then(|inserted| accepted(1, inserted));
            match result {
                Ok(()) => {
                    self.owned.remove(index);
                }
                Err(error) => {
                    first.get_or_insert(error);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    fn fail(&mut self, cause: ReceiveFailure<B::Error>) -> ReceiveError<B::Error> {
        let cleanup = self.release_all().err();
        ReceiveError { cause, cleanup }
    }

    fn validate(&self, events: &[KeyboardEvent]) -> Result<(), ReceiveFailure<B::Error>> {
        if !self.synchronized {
            return Err(ReceiveFailure::ResetRequired);
        }
        if events.is_empty() || events.len() > 256 {
            return Err(ReceiveFailure::InvalidEvent(Error::InvalidTransition));
        }
        let mut held: Vec<_> = self.owned.iter().map(|owned| owned.key).collect();
        for event in events {
            let KeyboardEvent::KeyEvent {
                epoch,
                key,
                down,
                repeat,
                repeat_count,
                ..
            } = *event
            else {
                return Err(ReceiveFailure::InvalidEvent(Error::InvalidTransition));
            };
            if epoch != self.epoch {
                return Err(ReceiveFailure::ResetRequired);
            }
            validate_key_identity(key).map_err(ReceiveFailure::InvalidEvent)?;
            if repeat_count == 0 || (!down && (repeat || repeat_count != 1)) {
                return Err(ReceiveFailure::InvalidEvent(Error::InvalidTransition));
            }
            let owned = held.iter().position(|held| held.same_physical_key(key));
            if down {
                if repeat != owned.is_some() || (owned.is_none() && held.len() >= 256) {
                    return Err(ReceiveFailure::InvalidEvent(Error::InvalidTransition));
                }
                if owned.is_none() {
                    held.push(key);
                }
            } else if let Some(index) = owned {
                held.remove(index);
            } else {
                return Err(ReceiveFailure::InvalidEvent(Error::InvalidTransition));
            }
        }
        Ok(())
    }

    fn transition(
        &mut self,
        key: KeyIdentity,
        down: bool,
        repeat_count: u16,
    ) -> Result<(), ReceiveFailure<B::Error>> {
        let identities: Vec<_> = self.owned.iter().map(|owned| owned.key).collect();
        let owned = self
            .owned
            .iter()
            .position(|owned| owned.key.same_physical_key(key));
        if down {
            self.backend
                .ensure_target(&identities)
                .map_err(ReceiveFailure::Backend)?;
            let candidate = if let Some(index) = owned {
                self.owned[index]
            } else {
                let code = self
                    .backend
                    .key_code(key)
                    .map_err(ReceiveFailure::Backend)?;
                if !(1..=0xfe).contains(&code) {
                    return Err(ReceiveFailure::InvalidKeyCode(code));
                }
                if self.owned.iter().any(|owned| owned.code == code)
                    || self
                        .backend
                        .is_down(code)
                        .map_err(ReceiveFailure::Backend)?
                {
                    return Err(ReceiveFailure::KeyAlreadyHeld(code));
                }
                OwnedKey { key, code }
            };
            let inserted = self
                .backend
                .insert(candidate.key, true, repeat_count)
                .map_err(ReceiveFailure::Backend)?;
            if inserted != 0 && owned.is_none() {
                self.owned.push(candidate);
            }
            accepted(repeat_count, inserted)
        } else {
            // Whole-batch validation proved this identity belongs to us.
            let index = owned.expect("validated owned UP");
            self.backend
                .ensure_owned_up(&identities)
                .map_err(ReceiveFailure::Backend)?;
            let inserted = self
                .backend
                .insert(self.owned[index].key, false, 1)
                .map_err(ReceiveFailure::Backend)?;
            accepted(1, inserted)?;
            self.owned.remove(index);
            Ok(())
        }
    }
}

fn accepted<E>(expected: u16, inserted: u16) -> Result<(), ReceiveFailure<E>> {
    if inserted < expected {
        Err(ReceiveFailure::PartialInsertion { expected, inserted })
    } else if inserted > expected {
        Err(ReceiveFailure::InvalidAcceptance { expected, inserted })
    } else {
        Ok(())
    }
}

fn stale<E>() -> ReceiveError<E> {
    ReceiveError {
        cause: ReceiveFailure::StaleBatch,
        cleanup: None,
    }
}
