use super::Runtime;
use anyremote_session::exchange::Request;
use anyremote_windows_exchange::{Exchange, Scope};
use tokio::sync::oneshot;

pub(crate) struct Permit {
    pub(crate) scope: Scope,
    pub(crate) native: Exchange,
}
pub(super) struct Exchanges {
    pub enabled: bool,
    native: Exchange,
    active: Option<(u64, Request, Scope)>,
}
impl Exchanges {
    pub fn cancel(&mut self) {
        if let Some((_, _, scope)) = self.active.take() {
            scope.revoke();
        }
    }
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            native: Exchange::with_medium_worker("--clipboard-worker"),
            active: None,
        }
    }
    pub fn finish(&mut self, connection: u64, request: Request) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.0 == connection && a.1 == request)
        {
            self.active.take();
        }
    }
    pub fn retire(&mut self, connection: u64, attachment: u64) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.0 == connection && a.1.attachment == attachment)
        {
            self.cancel();
        }
    }
}
impl Drop for Exchanges {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Runtime {
    fn exchange_allowed(&self, connection: u64, request: Request) -> bool {
        self.clipboard_exchange.enabled
            && self.authority.allowed()
            && self
                .state
                .attachment(connection, request.attachment)
                .is_ok_and(|binding| self.active.as_ref().is_some_and(|a| a.identity == *binding))
    }
    pub(super) fn exchange_current(&self, connection: u64, request: Request) -> bool {
        self.exchange_allowed(connection, request)
            && self
                .clipboard_exchange
                .active
                .as_ref()
                .is_some_and(|a| a.0 == connection && a.1 == request)
    }
    pub(super) fn resolve_exchange_drop_target(
        &self,
        connection: u64,
        request: Request,
    ) -> Option<(isize, [i32; 2])> {
        let [cx, cy] = request.drop_client_point?;
        if !self.exchange_current(connection, request) || !self.ordinary_desktop_ready() {
            return None;
        }
        let target = &self.active.as_ref()?.view.window().ok()?.target;
        target.validate().ok()?;
        let snapshot = target.snapshot().ok()?;
        if !snapshot.visible || snapshot.minimized {
            return None;
        }
        let screen_x = snapshot.client.left.checked_add(cx)?;
        let screen_y = snapshot.client.top.checked_add(cy)?;
        Some((target.hwnd().0 as isize, [screen_x, screen_y]))
    }
    pub(super) fn reconcile_exchange(&mut self) {
        if self
            .clipboard_exchange
            .active
            .as_ref()
            .is_some_and(|a| !self.exchange_allowed(a.0, a.1))
        {
            self.clipboard_exchange.cancel();
        }
    }
    pub(super) fn begin_exchange(
        &mut self,
        connection: u64,
        request: Request,
        reply: oneshot::Sender<Option<Permit>>,
    ) {
        let allowed =
            self.exchange_allowed(connection, request) && self.clipboard_exchange.active.is_none();
        if !allowed {
            let _ = reply.send(None);
            return;
        }
        let scope = Scope::default();
        let permit = Permit {
            scope: scope.clone(),
            native: self.clipboard_exchange.native.clone(),
        };
        if reply.send(Some(permit)).is_ok() {
            self.clipboard_exchange.active = Some((connection, request, scope));
        }
    }
}
