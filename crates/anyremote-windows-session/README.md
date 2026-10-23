# anyremote-windows-session

Windows logon lifetime identity, event-driven WTS observation and explicit user-process launch. MIT; Rust 1.88. Runtime APIs target current Windows. Serializable fact/identity types also compile on other platforms.

```rust,no_run
# #[cfg(windows)] fn main() -> Result<(), Box<dyn std::error::Error>> {
use anyremote_windows_session::Session;
let session = Session::current()?;
let observer = session.observe()?;
println!("{:?}", session.identity());
println!("{:?}", observer.current()?);
// Wait on observer.event() in your own event loop, then call try_recv().
// WTS facts do not themselves grant permission to send input.
# Ok(()) }
# #[cfg(not(windows))] fn main() {}
```

## Identity and observation

`SessionIdentity` binds session ID, user SID, token authentication LUID and WTS logon timestamp. `Session::open_checked` verifies persisted identity; deserialized data is not a native capability. `Session::open` prefers WTS's interactive user token and only permits a same-session fallback to the caller's token after matching its SID to the WTS account. A SYSTEM or alternate-user process in a user session cannot silently substitute its own SID. The retained token is never exposed or serialized. Fresh reads compare the original logon time; a reused session ID cannot repair an old handle.

`enumerate` excludes service session zero and explicit `WTSListen` entries before querying user-session facts: [Windows documents listeners as having no logged-on user](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/ne-wtsapi32-wts_connectstate_class). Other states, including Active and Disconnected, retain exact query-result ID checks and require a positive logon time. A failed candidate query fails enumeration instead of silently returning an incomplete directory.

`Session::observe` registers a dedicated WTS notification window before taking its initial snapshot. Its manual-reset event, `current`, `revision` and `try_recv` are local cached operations. Output has one slot: the newest snapshot plus accumulated transition hints. A short lock/unlock or console-return cycle is not erased by a newer snapshot. Hints are not authenticated facts; queries confirm state. `local_takeover` means the target became the physical console (or a console-connect hint was followed by that fact). It cannot distinguish a human action from the caller's own restore request. Unlock or protocol number zero alone never establishes console ownership.

Before a potentially blocking refresh, the observer invalidates its old cache and signals the event. `current` and `try_recv` return transient `Error::StateChanged`; consumers must suspend or revoke permission based on old facts while keeping the observer. Consuming this transient notice resets the event; the fresh result signals it again. Initial observation waits for a successful first query, but a subsequent native event can immediately invalidate that cache. Unrelated non-console notifications for other sessions do not invalidate the target.

`LockState::Unknown` is explicit. Failure to open the input desktop is not lock evidence and a UAC desktop is not reported as workstation lock. This crate does not observe TSF, keyboard state, provider readiness, desktop content or authorization. Consumers revoke/release input and text using their own session policy.

Queries, identity acquisition, observer initialization, native requests and process creation are synchronous and may block in Windows RPC. Put them outside latency-sensitive input actors. The observer's subsequent cached methods do not perform RPC. `stop` immediately invalidates cached state; `shutdown(timeout)` confirms actual thread exit within the caller's wait budget. Drop signals stop without joining a blocked query. A native query that never returns can retain one worker and its handles; there is no automatic restart or unbounded internal work queue. Applications needing guaranteed reclamation must isolate their native coordinator process.

## Explicit actions and completion

- `connect_console` uses the original source session and the currently observed console with `WTSConnectSessionW(..., false)`. It supplies an empty, non-null password and does not bypass Windows permission checks. Microsoft's documented empty-password case is a caller logged on as the same domain/user. A request can fail when called as SYSTEM; the coordinator can use an explicitly launched user-side helper. Success means requested, not restored.
- `lock` only runs from the target session's active `WinSta0\Default` desktop; callers in another session receive `WrongSession`. Any explicitly authorized user-side caller and its lifetime belong to the application. `LockWorkStation` success only initiates the operation; confirm `LockState::Locked` afterwards. Terminating its caller does not cancel an already submitted lock request. An already observed lock is a no-op.
- `disconnect` requests disconnection without logging off applications. Confirm the resulting state through observation.

There is no implicit restore or unlock, including in Drop. Returning a custom-provider session to console does not promise that the original lock state survives. Neither “lock then connect” nor “connect then lock” is claimed to provide an atomic locked-console handoff. The application must preserve original state, verify the final state, and keep recovery pending when it cannot prove completion. Provider installation, credentials, display topology, input cleanup and control grants remain application responsibilities.

## Process ownership

`Session::launch` requires LocalSystem with SeTcbPrivilege and the privileges required by CreateProcessAsUser. It always acquires the session's WTS primary user token; it never inherits the broker token. WTS does not promise that this token is non-elevated. `LaunchOptions::new` therefore defaults to `TokenPolicy::RequireNonElevated`: `TokenElevation` must be false and mandatory integrity must be at most medium (`0x2000`). Low and untrusted integrity are allowed; medium-plus, high and system integrity are rejected. This policy is checked before creation and again against the suspended process's actual token before resume. `Error::TokenPolicyViolation` preserves the requested policy, actual elevation and integrity RID. A rejected post-creation check uses the same bounded failed-launch cleanup path.

The library does not lower integrity, remove privileges or choose a linked token. This is an admission check, not a sandbox. Applications that intentionally require the exact WTS primary token including its existing elevation must explicitly select `TokenPolicy::SessionPrimary`; SID, logon identity and process lifetime validation still apply. Reopening an existing process through `Process::open_checked` checks identity, without retrospectively imposing a launch policy.

`LaunchOptions` names an absolute executable and optional absolute working directory. Arguments use Windows CRT quoting, no shell. The user environment is created without inheriting the broker environment, and no handles or standard streams are inherited. Applications needing logs can pass explicit file-path arguments to their own executable.

The user must already be logged on; the library does not load a profile or sign a user in. The new process starts suspended while its actual token, session and creation time are verified, then resumes. Failure before resume terminates only that newly created process. If exit cannot be confirmed, `Error::LaunchCleanup` retains its exact `ProcessLifetime` handle, along with the original operation and cleanup errors. The failed object is never returned as a verified session `Process`. Cloning that error retains the same native object.

`ProcessLifetime::identity` queries a serializable `ProcessLifetimeIdentity` (PID plus creation timestamp), without claiming a validated user token. Query failure leaves its handle available for waiting or explicit termination. `ProcessLifetime::open_checked` requires query, synchronization and termination rights, and returns `None` only for an absent PID or different creation time; access denial remains an error. Persisted lifetime identities require application authorization and a protected recovery record. `ProcessLifetime::terminate(code, timeout)` operates on the retained handle and succeeds only after exit confirmation. It cannot undo external side effects or an OS request submitted earlier. A failed, never-resumed launch can therefore be recovered differently from a running host that may own keyboard or TSF state.

`Process` retains PID, creation time, session identity and a borrowed waitable handle. `open_checked` rejects PID reuse. `lifetime()` shares its actual native object; reopened `Process` handles have query/wait rights only. `wait` only waits for that process, not its tree. Dropping either type does not kill it. Job assignment, APP-tree admission, process retention across network connections, restart and recovery policy belong to the host.

For a console-subsystem helper, select `CREATE_NO_WINDOW` explicitly; the default preserves normal process behavior and GUI windows are unaffected:

```rust,no_run
# #[cfg(windows)] fn example(session: &anyremote_windows_session::Session) -> Result<(), anyremote_windows_session::Error> {
let mut options = anyremote_windows_session::LaunchOptions::new(r"C:\Program Files\AnyRemote\host.exe");
options.create_no_window = true;
let process = session.launch(&options)?;
println!("started process {}", process.id());
# Ok(()) }
```

## Independent use and checks

```powershell
cargo run -p anyremote-windows-session --example observe
# Observe an explicit session as a suitably privileged coordinator:
cargo run -p anyremote-windows-session --example observe -- 2
cargo test -p anyremote-windows-session
cargo clippy -p anyremote-windows-session --all-targets -- -D warnings
cargo +1.88.0 check -p anyremote-windows-session --all-targets --locked
cargo package -p anyremote-windows-session --allow-dirty --locked
```

The observe example is read-only and exits on Enter. `actions` is an explicitly mutating example with `lock`, `connect-console`, `disconnect` and `launch`; run it only in a selected test session. No automated test switches, locks or disconnects a session. `tests/native.rs` contains ignored read-only tests for an interactive user session.

Native contracts: [WTSConnectSessionW](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsconnectsessionw), [LockWorkStation](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-lockworkstation), [WTSQueryUserToken](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsqueryusertoken), [CreateProcessAsUserW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessasuserw).
