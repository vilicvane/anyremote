//! The host confirms native input cleanup; transport closure alone cannot clear it.
use crate::protocol::*;
use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;

pub struct SessionState {
    session_id: u64,
    next_connection: u64,
    next_attachment: u64,
    connections: BTreeMap<u64, String>,
    attachments: BTreeMap<u64, Attachment>,
    selected_attachment: Option<u64>,
    lease: LeaseState,
    lease_connection: Option<u64>,
}
impl SessionState {
    pub fn new(session_id: u64) -> Result<Self> {
        ensure!(session_id != 0, "session ID must be nonzero");
        Ok(Self {
            session_id,
            next_connection: 1,
            next_attachment: 1,
            connections: BTreeMap::new(),
            attachments: BTreeMap::new(),
            selected_attachment: None,
            lease: LeaseState::Available,
            lease_connection: None,
        })
    }
    pub fn session_id(&self) -> u64 {
        self.session_id
    }
    pub fn connect(&mut self, authenticated_peer: String) -> Result<u64> {
        ensure!(
            !authenticated_peer.is_empty(),
            "authenticated peer identity is required"
        );
        ensure!(
            self.connections.len() < 32,
            "session connection limit reached"
        );
        let id = next(&mut self.next_connection)?;
        self.connections.insert(id, authenticated_peer);
        Ok(id)
    }
    pub fn attach(&mut self, connection: u64, target: ViewTarget) -> Result<Attachment> {
        ensure!(
            self.connections.contains_key(&connection),
            "connection is retired"
        );
        target.validate()?;
        ensure!(
            self.attachments.len() < 64,
            "session attachment limit reached"
        );
        let value = Attachment {
            id: next(&mut self.next_attachment)?,
            connection_id: connection,
            target,
        };
        if self.attachments.is_empty() && !matches!(self.lease, LeaseState::Held { .. }) {
            self.selected_attachment = Some(value.id);
        }
        self.attachments.insert(value.id, value.clone());
        Ok(value)
    }
    /// Selection is separate from keyboard/input admission. Another live
    /// connection's selection cannot be displaced even while its lease is idle.
    pub fn select(&mut self, connection: u64, attachment: u64) -> Result<()> {
        self.attachment(connection, attachment)?;
        if let Some(selected) = self.selected_attachment {
            ensure!(
                self.attachments
                    .get(&selected)
                    .is_some_and(|a| a.connection_id == connection),
                "another connection owns the selected view"
            );
            if selected == attachment {
                return Ok(());
            }
        }
        ensure!(
            self.lease == LeaseState::Available,
            "native input cleanup remains pending before view selection"
        );
        self.selected_attachment = Some(attachment);
        Ok(())
    }
    /// Retire only selection after native cleanup, retaining every live view.
    pub fn clear_selection(&mut self, connection: u64) -> Result<()> {
        ensure!(
            self.connections.contains_key(&connection),
            "connection is retired"
        );
        ensure!(
            self.lease == LeaseState::Available,
            "native cleanup remains pending"
        );
        if let Some(selected) = self.selected_attachment {
            self.attachment(connection, selected)?;
        }
        self.selected_attachment = None;
        Ok(())
    }
    pub fn attachment(&self, connection: u64, attachment: u64) -> Result<&Attachment> {
        ensure!(
            self.connections.contains_key(&connection),
            "connection is retired"
        );
        self.attachments
            .get(&attachment)
            .filter(|value| value.connection_id == connection)
            .ok_or_else(|| anyhow::anyhow!("attachment is stale or belongs to another connection"))
    }
    pub fn claim_control(&mut self, connection: u64, attachment: u64) -> Result<()> {
        self.attachment(connection, attachment)?;
        ensure!(
            self.selected_attachment == Some(attachment),
            "attachment is not selected"
        );
        match self.lease {
            LeaseState::Available => {
                self.lease = LeaseState::Held { attachment };
                self.lease_connection = Some(connection);
            }
            LeaseState::Held {
                attachment: current,
            } if current == attachment => {}
            LeaseState::Held { .. } => bail!("another attachment owns control"),
            LeaseState::Releasing { .. } => bail!("native input cleanup remains pending"),
        }
        Ok(())
    }
    pub fn require_control(&self, connection: u64, attachment: u64) -> Result<()> {
        self.attachment(connection, attachment)?;
        ensure!(
            self.lease == (LeaseState::Held { attachment }),
            "attachment does not own active control"
        );
        Ok(())
    }
    /// Verifies that `connection` still owns the active control lease for
    /// `attachment`, including after `attachment`'s source window closed mid-drag
    /// and was detached via `detach_retaining_gesture`.
    pub fn require_gesture_control(&self, connection: u64, attachment: u64) -> Result<()> {
        ensure!(
            self.connections.contains_key(&connection),
            "connection is retired"
        );
        ensure!(
            self.lease == (LeaseState::Held { attachment })
                && self.lease_connection == Some(connection),
            "connection does not own retained gesture control"
        );
        Ok(())
    }
    pub fn begin_release(&mut self, attachment: u64) -> Result<()> {
        match self.lease {
            LeaseState::Held {
                attachment: current,
            }
            | LeaseState::Releasing {
                attachment: current,
            } if current == attachment => self.lease = LeaseState::Releasing { attachment },
            _ => bail!("attachment does not own the control lease"),
        }
        Ok(())
    }
    /// Quarantines an available or owned lease into `Releasing` when a retiring
    /// attachment still has asynchronous viewport or native cleanup pending.
    pub fn hold_pending_cleanup(&mut self, attachment: u64) -> Result<()> {
        match self.lease {
            LeaseState::Available => {
                self.lease = LeaseState::Releasing { attachment };
                Ok(())
            }
            LeaseState::Held {
                attachment: current,
            }
            | LeaseState::Releasing {
                attachment: current,
            } if current == attachment => self.begin_release(attachment),
            _ => bail!("another attachment owns the control lease"),
        }
    }
    /// Only the native host may call this after successful release_all / recovery.
    pub fn confirm_released(&mut self, attachment: u64) -> Result<()> {
        ensure!(
            self.lease == (LeaseState::Releasing { attachment }),
            "release confirmation does not match pending ownership"
        );
        self.lease = LeaseState::Available;
        self.lease_connection = None;
        Ok(())
    }
    /// Retires the view immediately while retaining the active control lease
    /// for an in-flight cross-window drag gesture carried by a same-thread sibling.
    pub fn detach_retaining_gesture(&mut self, connection: u64, attachment: u64) -> Result<()> {
        self.attachment(connection, attachment)?;
        ensure!(
            self.lease == (LeaseState::Held { attachment })
                && self.lease_connection == Some(connection),
            "attachment does not own active gesture lease"
        );
        self.attachments.remove(&attachment);
        if self.selected_attachment == Some(attachment) {
            self.selected_attachment = None;
        }
        Ok(())
    }
    /// Retires the view immediately; returns whether native cleanup is required.
    pub fn detach(&mut self, connection: u64, attachment: u64) -> Result<bool> {
        self.attachment(connection, attachment)?;
        self.attachments.remove(&attachment);
        if self.selected_attachment == Some(attachment) {
            self.selected_attachment = None;
        }
        if self.lease == (LeaseState::Held { attachment })
            || self.lease == (LeaseState::Releasing { attachment })
        {
            self.begin_release(attachment)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    /// Retires all connection mappings. Returns the lease requiring native cleanup.
    pub fn disconnect(&mut self, connection: u64) -> Option<u64> {
        self.connections.remove(&connection);
        let release = match self.lease {
            LeaseState::Held { attachment } | LeaseState::Releasing { attachment }
                if self.lease_connection == Some(connection) =>
            {
                Some(attachment)
            }
            _ => None,
        };
        self.attachments
            .retain(|_, value| value.connection_id != connection);
        if self
            .selected_attachment
            .is_some_and(|id| !self.attachments.contains_key(&id))
        {
            self.selected_attachment = None;
        }
        if let Some(attachment) = release {
            self.lease = LeaseState::Releasing { attachment };
        }
        release
    }
    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id,
            attachments: self.attachments.values().cloned().collect(),
            selected_attachment: self.selected_attachment,
            lease: self.lease.clone(),
        }
    }
}
fn next(value: &mut u64) -> Result<u64> {
    let current = *value;
    *value = value
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("session identity exhausted"))?;
    Ok(current)
}
