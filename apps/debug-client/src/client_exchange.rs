use super::*;
use anyremote_windows_exchange::Scope;

pub(super) struct Operation {
    pub(super) id: u64,
    connection: u64,
    attachment: u64,
    scope: Scope,
}
impl Operation {
    pub(super) fn matches(&self, id: u64, connection: u64, attachment: u64) -> bool {
        (self.id, self.connection, self.attachment) == (id, connection, attachment)
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        self.scope.revoke();
    }
}

impl Client {
    pub(super) fn start_exchange(
        &mut self,
        id: u64,
        connection: u64,
        attachment: u64,
        action: crate::EmbeddedExchange,
    ) -> Result<()> {
        ensure!(
            id != 0
                && self.core.connection_id == Some(connection)
                && self.core.exchange_attachment() == Some(attachment),
            "clipboard exchange is not authorized for this mapping"
        );
        ensure!(
            self.exchange.is_none(),
            "clipboard exchange already running"
        );
        let scope = Scope::default();
        self.send(Outgoing::Exchange {
            id,
            connection_id: connection,
            attachment,
            action,
            scope: scope.clone(),
        })?;
        self.exchange = Some(Operation {
            id,
            connection,
            attachment,
            scope,
        });
        Ok(())
    }
    pub(super) fn cancel_exchange(&self, id: u64, connection: u64, attachment: u64) {
        if let Some(item) = self
            .exchange
            .as_ref()
            .filter(|e| e.matches(id, connection, attachment))
        {
            item.scope.cancel();
        }
    }
    pub(super) fn reconcile_exchange(&mut self) -> Result<()> {
        if self.exchange.as_ref().is_some_and(|e| {
            self.core.connection_id != Some(e.connection)
                || self.core.exchange_attachment() != Some(e.attachment)
        }) && let Some(item) = self.exchange.take()
        {
            item.scope.revoke();
            self.exchange_reply(
                item.id,
                Err("clipboard exchange ended with the mapping".into()),
            )?;
        }
        Ok(())
    }
    pub(super) fn exchange_reply(&self, id: u64, result: Result<(), String>) -> Result<()> {
        if let Some(observer) = &self.observer {
            observer(EmbeddedEvent::Reply { id, result });
            Ok(())
        } else {
            match result {
                Ok(()) => self.emit(json!({"event":"exchange_done","id":id})),
                Err(error) => self.error(id, "exchange", error),
            }
        }
    }
}
