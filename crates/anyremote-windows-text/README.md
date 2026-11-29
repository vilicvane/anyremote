# anyremote-windows-text

Event-driven remote Windows text sessions backed by a separately installed Text
Services Framework (TSF) input processor. This crate uses the portable
`anyremote-text` context and transaction model. It contains no network protocol,
client IME, candidate UI, installation, elevation, or application authorization.

`Session::open(TrackedWindow, Options)` starts an asynchronous attach to one
explicit top-level window and its UI-thread subtree. The target retains the
strong identity of `anyremote-windows-control`. The session's worker binds the
calling thread's desktop; the hook and COM interfaces remain on the target UI
thread. The matching-bitness DLL must already be registered, explicitly enabled
for the target user, and trusted by the host. Runtime activation does not enable
profiles or change the user's default. Medium-integrity hosts cannot hook elevated targets; original native
HRESULTs are preserved. Secure-desktop and cross-architecture brokering are not
provided.

Wait on the borrowed auto-reset `Session::event()` handle, then drain `try_recv()`.
`Ready` or `Failed` completes opening. `submit` accepts at most 16 outstanding,
strictly increasing request IDs; every accepted ID gets exactly one `Completed`,
including work queued before opening fails. Context notifications and refresh
requests coalesce; terminal results do not. `refresh` and `submit` never wait for
an application edit lock. The configurable deadline covers the complete native
dispatch plus edit wait, not each stage separately. Static contexts need no
timer.

A rejected background observation emits typed `Failed` and revokes the session,
including focus/context loss and unavailable contexts. It is never silently
published as a successful context. Re-establish authorized focus and wait for
confirmed cleanup before opening a replacement session. A request returning
`OutcomeUnknown` or `CleanupPending` also immediately revokes the current lease.
An in-flight background observation cancelled by this session's own revocation
ends without a failure event and still proceeds through native cleanup. Actual
deadlines and native wait failures remain observable. Cancelling a dispatched
write cannot establish whether it edited the document and remains `OutcomeUnknown`.

If revocation overlaps an already dispatched attach, the worker reads the target's
attach reply within the original deadline. A confirmed rejection before ownership
can finish cleanup immediately. An accepted attach still needs native detach or
release confirmation. A missing or uncertain reply keeps cleanup pending.

`Context::supported` means native composition is available. `can_insert` means a
single committed insertion is available. TSF composition starts only at a caret
so cancellation can preserve the original document formatting. A selected rich
range can instead use `Insert`. Standard legacy EDIT controls use guarded
`SendInput` Unicode insertion; they do not acquire fake TSF compositions.
Password, sensitive and read-only fields are rejected. Logical newlines are
normalized for TSF text stores and Win32 character input; UTF-16 surrogate pairs
are preserved. Native Unicode acceptance is queue acceptance, not proof that an
application has consumed every character. Partial acceptance is `OutcomeUnknown`,
never a retryable text rejection; a missing Unicode UP remains owned until
cleanup confirms release.

Composition/insert IDs and update serials are independent of keyboard epochs.
The TIP checks the lease, revocation event, exact root/focus, context epoch and
composition identity again when Windows grants an edit. Unknown edits must not
be replayed. `revoke`, `close` and Drop only signal cancellation: already-running
native work cannot be rolled back by signalling alone. Drop never joins the
worker. Retain and drain the session until `Closed` when cleanup proof matters.
The worker restores its original desktop before closing the owned desktop
handle; binding, restoration and close errors are reported as typed failures.
`Cleanup::Complete` requires confirmed native composition release and profile
restoration, or exit of the original process. A missing HWND or observer cookie
alone is insufficient. `Cleanup::Pending` must prevent a replacement text owner.
The host must coordinate this ownership with its keyboard/pointer lease.

Explicit detach and owner-exit notification share one cleanup operation. All
waiters receive the same terminal result; profile restoration runs after the
composition edit callback releases its document lock. A lease-owned message-only
window keeps that cleanup dispatch available after the application root closes.
The matching TIP signals a separate event for that lease once it has verified
profile restoration and released the owner. If a bounded detach reports
`Closed(Pending)`, retain the session to receive a later `Closed(Complete)`
when that event signals or the original process exits. Drop ends this wait.

Context caret rectangles use physical screen pixels. Events include matching
before/after `WindowSnapshot` facts when stable; otherwise caret data is removed.
Consumers must still compare that geometry against the current target before
placing UI. Document text stays in bounded shared mappings with default Windows
user/session access, independent random lease/request identities, and no network
endpoint. Processes already trusted to act as the same Windows user remain in
the local trust boundary.

The repository's `apps/windows-text-service` deployment package provides the
version-matched DLL exports and explicit installer. It uses new CLSID/profile and
message namespaces independent of the research TIP. The doc-hidden
`service_support` module is a private deployment ABI, not a consumer API.

Run `cargo run -p anyremote-windows-text --example observe -- HWND DLL_PATH` to
attach, print one metadata-only context, and close. This requires prior explicit
installation and an authorized foreground target. Native composition acceptance
is exercised by the repository's dedicated VM text fixture; unit tests alone do
not establish compatibility with every application.
