# Windows session coordinator

This private executable runs as LocalSystem and grants one exact existing Windows
logon lifetime to the separate interactive host. It never accepts network control
requests or a network resume operation. The provider and display-driver installers
are separate explicit operations; the coordinator does not restart TermService.

Pass `start --allow-clipboard-exchange` to grant the selected remote attachment
explicit clipboard and file exchange for this run. See [Windows exchange](../windows-exchange/README.md).

`start --allow-app-audio` grants app process-tree audio to the interactive
host for this run. `--virtual-microphone-endpoint ENDPOINT_ID` selects the
exact local render endpoint that can receive a separately authorized client
microphone. The PowerShell entry point exposes `-AllowAppAudio`,
`-AllowClipboardExchange` and `-VirtualMicrophoneEndpoint`.

`list` prints current native identities and WTS facts locally. `start` selects the
explicit session ID, verifies its account SID and original logon/lock state, and
retains that full identity throughout the run. The initial state must be Active
and explicitly Unlocked. Locked, unknown or inactive sessions are rejected before
the run journal, provider registration or connection request; unlock locally first.
Use a fresh run directory whose existing parent is owned by SYSTEM/Administrators
with a protected DACL. Ordinary users must not be able to replace its ancestors.
Reparse paths, existing files/events and existing run directories are rejected.

```powershell
# Execute these coordinator commands as LocalSystem.
anyremote-windows-session-host list
anyremote-windows-session-host start --session-id 1 `
  --run-directory C:\ProgramData\AnyRemote\SessionRuns\new-run `
  --provider C:\ProtectedStaging\anyremote_windows_session_provider.dll `
  --host C:\ProtectedStaging\anyremote-windows-host.exe `
  --identity C:\ProtectedStaging\server.json `
  --launchers C:\ProtectedStaging\launchers.json `
  --credential-file C:\ProtectedStaging\credential.bin `
  --user Example --domain COMPUTER --listen 0.0.0.0:44330 --software
```

The encrypted credential must already be protected against unprivileged writes.
It is copied inside the same Windows machine, never printed or sent over QUIC.
`protect-credential --output ABSOLUTE_NEW_FILE` can create machine-DPAPI ciphertext
from a non-echoing interactive console. Run that helper elevated with a protected
output parent. Passwords are not accepted as command-line arguments or plaintext
files; redirected stdin is rejected. Its temporary UTF-16 buffer is zeroed.

Optional `start --text-service ABSOLUTE_REGISTERED_TIP_DLL` enables the host's
remote TSF path. The DLL must already exist at a protected absolute path and be
registered for the target user. The coordinator forwards that exact path without
copying or installing it; omitting the option keeps text service integration off.

Optional `start --desktop --input-broker ABSOLUTE_INSTALLED_EXE` selects the
protected High desktop helper. The supported wrapper is
`Start-WindowsSession.ps1 -Desktop -InputBroker ABSOLUTE_INSTALLED_EXE`.
The backend choice is required in the private agent configuration and journal;
old records are not automatically migrated. The High03 native gate verified
delayed local consent, remote admission, held-key return and combined cleanup.
Failure recovery and cancellation require their own evidence.

The coordinator copies immutable provider/agent inputs with explicit ACLs, creates
run-scoped events and writes `journal.json` before changing the Windows connection.
Each journal replacement flushes file data and uses an atomic write-through rename.
`prepared` JSONL contains `provider_dll` and `provider_record`. The local runner
then stops the verified TermService and its running dependencies and confirms the
old instance retired before installing that exact DLL using
`Install-WindowsSessionProvider.ps1`. A service trigger may already have started a
new instance; the wrapper starts only services still stopped and never stops the
new instance after registration. This order prevents the new provider's first
connection from entering a service instance that the wrapper then restarts.
After installation and service reload, the wrapper signals the exact protected
`installation_ready_event` published by `prepared`, within its 300-second
installation deadline. Before this Go barrier the coordinator creates neither a
WTS observer nor an interactive host. Connect is a retained manual-reset event;
late provider loading can observe it. Handoff has a separate 120-second ceiling,
further shortened by a prepared High helper's monotonic cutoff. No retry creates
a second connection attempt.

For Medium-only runs, provider logon/display confirmation and a fresh active,
unlocked remote snapshot precede creation of the interactive host. High runs
launch H on the original console after Go, complete genuine local UAC, and park
the input-free bootstrap before requesting provider handoff. Only verified remote
admission permits the one-time Activate and creation of the High input owner.
Host launches
explicitly require a non-elevated session primary token with integrity no higher
than Medium. Elevated or Medium-plus tokens are rejected; no linked token is
selected implicitly. They run on the selected session's default desktop, without
inherited handles or console windows. Host `Ready` confirms its listener is bound. The coordinator then
waits on native session changes, owned process handles and explicit events.

Provider notification callbacks do not call WTS. `LogonNotify` checks the supplied
token's SID, session ID and original authentication LUID, then wakes its worker.
Only that worker, after the native connection calls return and a fresh original-logon
query succeeds, signals provider `Ready`. A missing or mismatched token is rejected;
`DisplayReady` alone does not authorize remote input admission.

Accepted native keyboard/pointer operations and admitted user text operations
signal one auto-reset
`InputActivity` event, named by both run ID and authorization generation. The
coordinator owns and retains it with a protected ACL: SYSTEM/Administrators have
management access, the target user receives only `EVENT_MODIFY_STATE`, and
TermService receives only `SYNCHRONIZE`. The host cannot consume the event and the
provider cannot signal it. Bursts coalesce into one pending notification; there
is no input queue or polling timer. The provider's existing worker updates a
monotonic connection-relative idle clock when it consumes activity. Before any
input, that clock starts at connection-object creation. `GetLastInputTime` reads
elapsed idle milliseconds without calling WTS or waiting on the host. Queries,
reset, release and cleanup do not count as activity. Notifications neither extend
startup deadlines nor grant or renew authority. Text Apply counts when admitted
to the asynchronous native path, without claiming that its edit has completed;
later rejection or an unknown outcome retains its own typed result. Signal
failure revokes host authority while preserving the actual input result.

Connection setup has a separate observation policy: lock/unlock and console
disconnect transitions of the original logon do not revoke an authority that has
not yet been granted. A repeated initial console-connect is not a human takeover.
Once an active remote state with a known different console session has been
observed, a return to the original console cancels setup. A missing console ID is
only a transition, never admission evidence. Ready and display notifications do
not bypass pending session observations. Before remote admission, the coordinator
reopens the full original identity and requires a fresh active, unlocked remote
snapshot. High H revalidates that admitted connection epoch and the shared
GetTickCount64 cutoff immediately before StartOwner; Revoke, Return and Stop are
observed throughout preparation and activation.
After verified remote admission, the strict running-session revocation policy applies.

`session_observed`, `session_refreshing`, `startup_identity_checked` and
`startup_rejected` JSONL records expose the phase, observation revision, causes and
decision. Conflicting coalesced handoff facts, or cancellation before an in-flight
refresh completes, persist `handoff_ambiguous` independently of confirmed local
takeover. Recovery may confirm input cleanup and provider Close, but cannot
automatically connect/lock or report Complete for that ambiguous run. Journals
without the required `handoff_ambiguous` or `launch_recovery` fields must use their
matching original coordinator binary; they are not migrated in place.

```powershell
anyremote-windows-session-host return --run-directory C:\ProgramData\AnyRemote\SessionRuns\new-run
# After the coordinator reports returned, clients may still query LocalOnly.
anyremote-windows-session-host stop --run-directory C:\ProgramData\AnyRemote\SessionRuns\new-run
# If the original coordinator has exited:
anyremote-windows-session-host recover --run-directory C:\ProgramData\AnyRemote\SessionRuns\new-run
```

Return first revokes interactive authority and waits for `Cleaned`, proving that
keyboard/pointer and text ownership were released. It then requests provider
revocation and waits for native `Close`/`Done`; `Failed` is not that proof. The
coordinator never launches a lock helper or submits `LockWorkStation`. That request
is asynchronous and killing its caller cannot cancel an already submitted lock.
The tested provider/console handoff also does not preserve an existing lock.
An anomalous originally locked record therefore remains Pending until actual
local takeover and native provider Close are observed; it never initiates provider
Close, console connection or a later re-lock to claim safe restoration. A confirmed
local takeover is never re-locked. The public library still exposes an explicit
native lock request for applications that intentionally choose it. Native RPC
entry itself has no cancellable deadline; bounded waits limit confirmation only.

After confirmed return, the host remains available for read-only queries until
the explicit local `stop`. APP processes are not terminated by stop or disconnect.
`recover` verifies the original logon and process lifetimes, reuses only existing
owned events and persisted confirmations, and never treats a dead host as proof
of input cleanup. Missing confirmation or ambiguous process state leaves a durable
`Pending` diagnostic for local recovery; it does not authorize another grant.
Once `Cleaned` was persisted, host exit or PID reuse cannot block the remaining
provider and console restoration. The old host is reopened only when that proof
is still missing; host liveness after restoration is reported separately.
Before starting the host, the required `launch_recovery` field becomes `Unknown`.
A completed launch records its verified host identity and sets this field to `Clear`.
If validation failed before resume, `Error::LaunchCleanup` retains the exact native
`ProcessLifetime` even when its token is invalid. The coordinator records its
separate `ProcessLifetimeIdentity` (PID and creation time) as `Suspended`, then
attempts bounded termination.
Only confirmed exit clears the launch intent; this does not manufacture an input
cleanup receipt. Recovery can finish this exact never-resumed process after the
controller exits. Missing identity or access denial remains Pending and blocks
explicit provider/console restoration. A crash whose launch outcome is unknown
also remains Pending; a running host's exit never substitutes for `Cleaned`.
After successful recovery, `stop` can signal the exact surviving host even when
the original coordinator has exited; it still requires all persisted return proofs.

The coordinator pre-creates `provider-close.json` with an empty body. Only the
provider service may write its content; it cannot replace the file or change its
ACL. The provider retains the handle before entering callbacks and writes a bounded,
run/logon/controller-bound receipt from actual native `Close`, including the exact
authentication LUID, flushing it before
signaling `Done`. Recovery verifies the protected path and exact binding, so the
proof survives release of every event handle. Ordinary provider logs are diagnostic
only. Missing, empty, partial or foreign receipts remain unproven; neither startup
failure nor an absent connection log establishes that no connection was created.

Portable tests exercise the proof requirements independently of Windows mutation.
Return from an initially Active/Unlocked session, rejection of locked starts,
local takeover and controller-death recovery require the guarded Windows VM
acceptance run; compilation does not establish them. Automatic preservation or
restoration of an original lock is unsupported and belongs to a future phase.
