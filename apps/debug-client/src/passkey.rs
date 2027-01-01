//! Session-bound local Windows WebAuthn forwarding for policy-checked requests
//! from an authenticated paired host. A grant is created by the local client,
//! never deserialized. Dropping either the grant or its pending request revokes
//! the operation.
mod owner;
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
    policy: Arc<Policy>,
    last_operation: u64,
    active: Option<(Binding, Option<[u8; 16]>, Arc<Job>)>,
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
        let remote_cancel = request.cancellation_id();
        let deadline = Instant::now() + Duration::from_millis(request.summary().timeout_ms.into());
        let (send, receive) = oneshot::channel();
        thread::Builder::new()
            .name("passkey-owner".into())
            .spawn(move || {
                let result = run(&worker_job, &policy, binding, request, deadline);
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
    policy: &Policy,
    binding: Binding,
    request: Prepared,
    deadline: Instant,
) -> Outcome {
    if job.revoked() || Instant::now() >= deadline {
        return Err(Reject::Cancelled);
    }
    // Windows Security itself displays the target RP/account and enforces local
    // user verification / hardware presence for every ceremony, so we invoke
    // `webauthn.dll` directly on an invisible owner HWND without a redundant
    // intermediate AnyRemote confirmation popup.
    let kind = request.summary().kind;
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
    .map_err(|err| {
        crate::log_diagnostic(&format!(
            "passkey prepare failed kind={kind:?} err_kind={:?}",
            err.kind(),
        ));
        Reject::Unsupported
    })?;
    job.install(operation.cancellation())?;
    let owner = owner::Window::new()?;
    execute_with_owner(&owner, job, deadline, move |hwnd| {
        match operation.execute(hwnd) {
            Ok(cred) => {
                let transport = match &cred {
                    Credential::Created(c) => c.used_transport,
                    Credential::Assertion(a) => a.used_transport,
                };
                crate::log_diagnostic(&format!("passkey ok kind={kind:?} transport={transport}"));
                Ok(cred)
            }
            Err(err) => {
                let hr = err.hresult().map(|v| v as u32);
                crate::log_diagnostic(&format!(
                    "passkey native failed kind={kind:?} err_kind={:?} hresult={:#010x}",
                    err.kind(),
                    hr.unwrap_or(0),
                ));
                if err.kind() == anyremote_windows_webauthn::ErrorKind::Cancelled
                    || matches!(hr, Some(0x8009_0036 | 0x8007_04c7))
                {
                    Err(Reject::Cancelled)
                } else {
                    Err(Reject::Unsupported)
                }
            }
        }
    })
}

fn execute_with_owner<T: Send + 'static>(
    owner: &owner::Window,
    job: &Job,
    deadline: Instant,
    call: impl FnOnce(HWND) -> Result<T, Reject> + Send + 'static,
) -> Result<T, Reject> {
    if job.revoked() || Instant::now() >= deadline {
        owner.hide();
        return Err(Reject::Cancelled);
    }
    let hwnd_raw = owner.hwnd().0 as usize;
    let worker = thread::Builder::new()
        .name("passkey-system".into())
        .spawn(move || call(HWND(hwnd_raw as *mut _)))
        .map_err(|_| Reject::Unsupported)?;
    // Keep the owner HWND alive and servicing STA messages until the native
    // call exits, even after cancellation or network drop.
    loop {
        if Instant::now() >= deadline {
            job.revoke();
        }
        if job.revoked() {
            owner.hide();
        }
        if worker.is_finished() {
            let result = worker.join().unwrap_or(Err(Reject::Cancelled));
            return if job.revoked() {
                Err(Reject::Cancelled)
            } else {
                result
            };
        }
        if owner
            .pump(
                &[job.handle(), HANDLE(worker.as_raw_handle())],
                (!job.revoked()).then_some(deadline),
            )
            .is_err()
        {
            job.revoke();
            owner.hide();
            let _ = worker.join();
            return Err(Reject::Cancelled);
        }
    }
}
