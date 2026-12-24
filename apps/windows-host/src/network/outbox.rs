//! Separate bounded input traffic from ordered control traffic. Only scalar
//! directory notifications receive the catalogue burst allowance.
use crate::runtime::Outbound;
use anyremote_session::ServerEvent;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

const ORDINARY_CAPACITY: usize = 256;
// Keep host input reply capacity strictly above the client's 256 in-flight
// pending-request bound so a burst of touchpad/mouse input can never overflow
// the host's input reply lane before replies drain.
const INPUT_CAPACITY: usize = 512;
// An initial catalogue plus a complete replacement without any intervening
// network progress: Open N, Close N, AppClosed <= N, replacement Open N.
const CATALOG_CAPACITY: usize = 4 * crate::family::MAX_MEMBERS;

#[derive(Clone)]
pub(crate) struct Sender(Kind);

#[derive(Clone)]
enum Kind {
    Network {
        feedback: tokio::sync::watch::Sender<Option<anyremote_session::drag_feedback::Packet>>,
        control: mpsc::Sender<Delivery>,
        input: mpsc::Sender<Delivery>,
        ordinary: Arc<Semaphore>,
        catalog: Arc<Semaphore>,
        inputs: Arc<Semaphore>,
    },
    // Existing actor fixtures deliberately use small, directly inspectable
    // queues. The network tests below exercise the real budgets and writers.
    #[cfg(test)]
    Fixture(mpsc::Sender<Outbound>),
}

pub(crate) struct Delivery {
    pub(crate) event: ServerEvent,
    // Count a message until the writer has finished with it, not just until
    // dequeue. In particular a blocked image write cannot free its budget.
    _budget: OwnedSemaphorePermit,
}

pub(crate) struct Reservation<'a> {
    event: Outbound,
    slot: Slot<'a>,
}

enum Slot<'a> {
    Network(mpsc::Permit<'a, Delivery>, OwnedSemaphorePermit),
    #[cfg(test)]
    Fixture(mpsc::Permit<'a, Outbound>),
}

pub(crate) fn channel() -> (Sender, mpsc::Receiver<Delivery>, mpsc::Receiver<Delivery>) {
    let (control, control_output) = mpsc::channel(CATALOG_CAPACITY + ORDINARY_CAPACITY);
    let (input, input_output) = mpsc::channel(INPUT_CAPACITY);
    (
        Sender(Kind::Network {
            feedback: tokio::sync::watch::channel(None).0,
            control,
            input,
            ordinary: Arc::new(Semaphore::new(ORDINARY_CAPACITY)),
            catalog: Arc::new(Semaphore::new(CATALOG_CAPACITY)),
            inputs: Arc::new(Semaphore::new(INPUT_CAPACITY)),
        }),
        control_output,
        input_output,
    )
}

fn is_catalog(event: &ServerEvent) -> bool {
    matches!(
        event,
        ServerEvent::WindowOpened { .. }
            | ServerEvent::WindowChanged { .. }
            | ServerEvent::WindowClosed { .. }
            | ServerEvent::AppClosed { .. }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReserveError {
    Full(&'static str),
    Closed(&'static str),
}

impl Sender {
    /// A capture can be revoked and reacquired during one physical press. Number its
    /// samples (including immediate clears) across helper restarts. Only the actor
    /// owning the press may publish a terminal END.
    pub(crate) fn publish_visual_sample(
        &self,
        mut packet: anyremote_session::drag_feedback::Packet,
    ) {
        match &self.0 {
            Kind::Network { feedback, .. } => {
                feedback.send_if_modified(|last| {
                    let previous = last
                        .as_ref()
                        .filter(|p| {
                            p.header.attachment == packet.header.attachment
                                && p.header.press == packet.header.press
                        })
                        .map_or(0, |p| p.header.sequence);
                    let Some(sequence) = previous
                        .checked_add(1)
                        .filter(|n| *n != anyremote_session::drag_feedback::END)
                    else {
                        return false;
                    };
                    packet.header.sequence = sequence;
                    *last = Some(packet);
                    true
                });
            }
            #[cfg(test)]
            Kind::Fixture(_) => {}
        }
    }

    pub(crate) fn publish_feedback(&self, packet: anyremote_session::drag_feedback::Packet) {
        match &self.0 {
            Kind::Network { feedback, .. } => {
                feedback.send_replace(Some(packet));
            }
            #[cfg(test)]
            Kind::Fixture(_) => {}
        }
    }
    pub(crate) fn feedback(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<anyremote_session::drag_feedback::Packet>> {
        match &self.0 {
            Kind::Network { feedback, .. } => feedback.subscribe(),
            #[cfg(test)]
            Kind::Fixture(_) => tokio::sync::watch::channel(None).1,
        }
    }
    pub(crate) fn reserve(&self, event: Outbound) -> Result<Reservation<'_>, ReserveError> {
        let slot = match &self.0 {
            Kind::Network {
                control,
                input,
                ordinary,
                catalog,
                inputs,
                ..
            } => {
                let (lane, queue, budget) = match &event {
                    Outbound::Input(_) => ("input", input, inputs),
                    Outbound::Control(event) if is_catalog(event) => ("catalog", control, catalog),
                    Outbound::Control(_) => ("ordinary", control, ordinary),
                };
                if queue.is_closed() {
                    return Err(ReserveError::Closed(lane));
                }
                let budget = Arc::clone(budget)
                    .try_acquire_owned()
                    .map_err(|_| ReserveError::Full(lane))?;
                let permit = queue.try_reserve().map_err(|err| match err {
                    mpsc::error::TrySendError::Full(_) => ReserveError::Full(lane),
                    mpsc::error::TrySendError::Closed(_) => ReserveError::Closed(lane),
                })?;
                Slot::Network(permit, budget)
            }
            #[cfg(test)]
            Kind::Fixture(queue) => {
                Slot::Fixture(queue.try_reserve().map_err(|err| match err {
                    mpsc::error::TrySendError::Full(_) => ReserveError::Full("fixture"),
                    mpsc::error::TrySendError::Closed(_) => ReserveError::Closed("fixture"),
                })?)
            }
        };
        Ok(Reservation { event, slot })
    }

    pub(crate) fn try_send(&self, event: Outbound) -> Result<(), ReserveError> {
        self.reserve(event)?.send();
        Ok(())
    }
}

impl Reservation<'_> {
    pub(crate) fn event(&self) -> &Outbound {
        &self.event
    }

    pub(crate) fn send(self) {
        match self.slot {
            Slot::Network(permit, budget) => {
                let (Outbound::Input(event) | Outbound::Control(event)) = self.event;
                permit.send(Delivery {
                    event,
                    _budget: budget,
                });
            }
            #[cfg(test)]
            Slot::Fixture(permit) => permit.send(self.event),
        }
    }
}

#[cfg(test)]
impl From<mpsc::Sender<Outbound>> for Sender {
    fn from(sender: mpsc::Sender<Outbound>) -> Self {
        Self(Kind::Fixture(sender))
    }
}

#[cfg(test)]
pub(crate) mod tests;
