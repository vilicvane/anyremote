//! Per-request local approval for a policy-checked request from an authenticated
//! Windows session. A grant is created by the local client, never deserialized.
//! Dropping either the grant or its pending request revokes the operation.
mod dialog;
#[cfg(test)]
mod tests;

use anyremote_windows_passkey::{Consent, NativeRequest, Policy, Prepared, Reject};
use anyremote_windows_webauthn::{Cancellation, Credential};
use std::{
    net::SocketAddr,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};
use windows::Win32::{
    Foundation::{HANDLE, HWND},
    System::Threading::{CreateEventW, SetEvent},
};

/// Identity from the authenticated control session and the digest of the exact
/// RDPEWA packet. Operation IDs increase for the lifetime of a grant.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub session_id: u64,
    pub connection_id: u64,
    pub grant_id: u64,
    pub operation_id: u64,
    pub request_sha256: [u8; 32],
}

pub type Outcome = Result<Credential, Reject>;

pub struct NativeGrant {
    session: u64,
    connection: u64,
    grant: u64,
    peer: Peer,
    policy: Arc<Policy>,
    last_operation: u64,
    active: Option<(Binding, Option<[u8; 16]>, Arc<Job>)>,
}
#[derive(Clone)]
struct Peer {
    address: SocketAddr,
    fingerprint: String,
}

impl NativeGrant {
    /// The fingerprint must come from the local QUIC certificate inspection,
    /// and the policy from the client's local configuration.
    pub fn new(
        session: u64,
        connection: u64,
        grant: u64,
        address: SocketAddr,
        peer: String,
        policy: Policy,
    ) -> Result<Self, Reject> {
        if session == 0
            || connection == 0
            || grant == 0
            || address.port() == 0
            || peer.len() != 64
            || !peer.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Reject::Denied);
        }
        Ok(Self {
            session,
            connection,
            grant,
            peer: Peer {
                address,
                fingerprint: peer,
            },
            policy: Arc::new(policy),
            last_operation: 0,
            active: None,
        })
    }

    pub fn session_binding(&self) -> (u64, u64, u64) {
        (self.session, self.connection, self.grant)
    }

    pub fn begin(&mut self, binding: Binding, request: Prepared) -> Result<Pending, Reject> {
        if (binding.session_id, binding.connection_id, binding.grant_id)
            != (self.session, self.connection, self.grant)
            || binding.operation_id <= self.last_operation
            || binding.request_sha256 != request.summary().request_sha256
            || !self.policy.permits(&request)
        {
            return Err(Reject::Denied);
        }
        self.last_operation = binding.operation_id;
        // A result not yet consumed by the stream still belongs to this grant.
        // Keep its cancellation token reachable until its Pending is dropped.
        if self
            .active
            .as_ref()
            .is_some_and(|(_, _, job)| !job.revoked())
        {
            return Err(Reject::Denied);
        }
        // A slow system provider may still own an HWND after a reconnect and
        // cancellation. Do not allow two local choosers to overlap.
        let slot = NativeSlot::acquire()?;
        let job = Arc::new(Job::new()?);
        let worker_job = job.clone();
        let policy = self.policy.clone();
        let peer = self.peer.clone();
        let remote_cancel = request.cancellation_id();
        let deadline = Instant::now() + Duration::from_millis(request.summary().timeout_ms.into());
        let (send, receive) = oneshot::channel();
        thread::Builder::new()
            .name("passkey-consent".into())
            .spawn(move || {
                let result = run(&worker_job, &peer, &policy, binding, request, deadline);
                drop(slot);
                let _ = send.send(result);
            })
            .map_err(|_| Reject::Unsupported)?;
        self.active = Some((binding, remote_cancel, job.clone()));
        Ok(Pending { job, receive })
    }

    pub fn cancel(&self, binding: Binding) {
        if let Some((key, _, job)) = &self.active
            && *key == binding
        {
            job.revoke();
        }
    }

    pub fn cancel_by_remote_id(&self, cancellation: [u8; 16]) -> bool {
        if let Some((_, Some(remote_id), job)) = &self.active
            && *remote_id == cancellation
        {
            job.revoke();
            return true;
        }
        false
    }
}
impl Drop for NativeGrant {
    fn drop(&mut self) {
        if let Some((_, _, job)) = self.active.take() {
            job.revoke();
        }
    }
}

pub struct Pending {
    job: Arc<Job>,
    receive: oneshot::Receiver<Outcome>,
}
impl Pending {
    /// Cancellation releases the network waiter even if a native provider takes
    /// longer to return. A late result from that provider is discarded.
    pub async fn result(mut self) -> Outcome {
        let mut cancelled = self.job.cancelled.subscribe();
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|cancelled| *cancelled) => Err(Reject::Cancelled),
            native = &mut self.receive => if self.job.revoked(){Err(Reject::Cancelled)}else{native.unwrap_or(Err(Reject::Cancelled))},
        }
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.job.revoke();
    }
}

static NATIVE_BUSY: AtomicBool = AtomicBool::new(false);
struct NativeSlot;
impl NativeSlot {
    fn acquire() -> Result<Self, Reject> {
        NATIVE_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| Reject::Denied)
    }
}
impl Drop for NativeSlot {
    fn drop(&mut self) {
        NATIVE_BUSY.store(false, Ordering::Release);
    }
}

struct Job {
    wake: OwnedHandle,
    cancelled: watch::Sender<bool>,
    native: Mutex<Option<Cancellation>>,
}
impl Job {
    fn new() -> Result<Self, Reject> {
        // SAFETY: unnamed process-local auto-reset event, exclusively owned here.
        let wake =
            unsafe { CreateEventW(None, false, false, None) }.map_err(|_| Reject::Unsupported)?;
        // SAFETY: ownership of the newly allocated HANDLE is transferred once.
        let wake = unsafe { OwnedHandle::from_raw_handle(wake.0) };
        Ok(Self {
            wake,
            cancelled: watch::channel(false).0,
            native: Mutex::new(None),
        })
    }
    fn handle(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }
    fn signal(&self) {
        // SAFETY: the event stays live for the duration of this borrow.
        let _ = unsafe { SetEvent(self.handle()) };
    }
    fn revoked(&self) -> bool {
        *self.cancelled.borrow()
    }
    fn revoke(&self) {
        if self.cancelled.send_replace(true) {
            return;
        }
        self.signal();
        // The token's own lock synchronizes with WebAuthN native entry. Its
        // Windows cancellation is best effort; never retry the ceremony.
        let native = self
            .native
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(native) = native {
            let _ = native.cancel();
        }
    }
    fn install(&self, token: Cancellation) -> Result<(), Reject> {
        let mut native = self.native.lock().unwrap_or_else(|e| e.into_inner());
        if self.revoked() {
            return Err(Reject::Cancelled);
        }
        *native = Some(token);
        Ok(())
    }
}

fn run(
    job: &Arc<Job>,
    peer: &Peer,
    policy: &Policy,
    binding: Binding,
    request: Prepared,
    deadline: Instant,
) -> Outcome {
    if job.revoked() {
        return Err(Reject::Cancelled);
    }
    let ui = dialog::Window::new(peer, request.summary())?;
    execute_with_consent(&ui, job, policy, binding, request, deadline)
}

fn execute_with_consent(
    ui: &dialog::Window,
    job: &Job,
    policy: &Policy,
    binding: Binding,
    request: Prepared,
    deadline: Instant,
) -> Outcome {
    while !job.revoked() && Instant::now() < deadline {
        match ui.decision() {
            dialog::Decision::Wait => ui.pump(&[job.handle()], Some(deadline))?,
            dialog::Decision::Deny => return Err(Reject::Cancelled),
            dialog::Decision::Allow => break,
        }
    }
    if job.revoked() || Instant::now() >= deadline {
        return Err(Reject::Cancelled);
    }
    let authorized = request.authorize(
        policy,
        Consent::AllowOnce {
            request_sha256: binding.request_sha256,
        },
    )?;
    let operation = match authorized.into_native() {
        NativeRequest::Create(create) => create.prepare(),
        NativeRequest::Get(get) => get.prepare(),
    }
    .map_err(|_| Reject::Unsupported)?;
    job.install(operation.cancellation())?;
    ui.authenticating();
    let owner = ui.hwnd().0 as usize;
    let worker = thread::Builder::new()
        .name("passkey-system".into())
        .spawn(move || {
            operation.execute(HWND(owner as *mut _)).map_err(|err| {
                if err.kind() == anyremote_windows_webauthn::ErrorKind::Cancelled
                    || matches!(
                        err.hresult().map(|v| v as u32),
                        Some(0x8009_0036 | 0x8007_04c7)
                    )
                {
                    Reject::Cancelled
                } else {
                    Reject::Unsupported
                }
            })
        })
        .map_err(|_| Reject::Unsupported)?;
    // Keep the owner alive and servicing messages until the native call exits,
    // including when its reply has already been dropped by the network actor.
    loop {
        if Instant::now() >= deadline || ui.decision() == dialog::Decision::Deny {
            job.revoke();
        }
        if job.revoked() {
            ui.hide();
        }
        if worker.is_finished() {
            let result = worker.join().unwrap_or(Err(Reject::Cancelled));
            return if job.revoked() {
                Err(Reject::Cancelled)
            } else {
                result
            };
        }
        if ui
            .pump(
                &[job.handle(), HANDLE(worker.as_raw_handle())],
                (!job.revoked()).then_some(deadline),
            )
            .is_err()
        {
            job.revoke();
            let _ = worker.join();
            return Err(Reject::Cancelled);
        }
    }
}
