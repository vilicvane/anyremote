# Windows session provider

This private deployable DLL implements the Windows RDS protocol-provider interfaces for one explicitly selected existing session. It is not a network transport or a standalone login service. `anyremote-windows-session-host` owns authorization, credentials, connection lifetime, APP hosts, and restoration policy. Reusable Windows session identity/notification/process-launch APIs live in `anyremote-windows-session`; vendor-specific display topology control is not a public crate API.

## Identity and control

The formal component has its own CLSID `{0A735592-0A79-45E3-A0B0-F8CCED661197}`, listener `AnyRemoteSession`, and DLL `anyremote_windows_session_provider.dll`. It neither replaces nor configures the research provider. Windows persists the protocol identity on a connected session; a session previously claimed by another custom provider may reject this provider. Registration coexistence does not imply session handoff compatibility.

The private controller contract is [src/model.rs](src/model.rs). The coordinator writes `connection.json` alongside the DLL in a fresh protected directory, then creates every named event before the provider is loaded. The file describes a nonzero generation, random run UUID, exact session ID, original WTS logon time and interactive authentication LUID, account SID/name/domain, controller PID/creation time, and an absolute machine-DPAPI credential path. The credential payload is UTF-16LE password bytes without a terminal zero; it is decrypted only by the provider worker, validated with Windows authentication, and volatile-zeroed on release. Passwords and virtual-channel content are never logged.

The directory, DLL, config and credential must permit changes only to SYSTEM and Administrators. `NT SERVICE\TermService` needs read/execute access to files, read access to credentials, event rights, and `PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE` access to the controller process. Logs have a separate service-writable child directory. Event names alone confer no authority.

The coordinator creates manual-reset `Global\AnyRemote.Session.{run_id}.{suffix}` events with protected ACLs:

| Event | Direction | Meaning |
| --- | --- | --- |
| `Connect` | controller → provider | Authorize the one connection attempt |
| `Revoke` | controller → provider | Request connection termination |
| `Ready` | provider → controller | `LogonNotify` token matched the original identity and the worker revalidated the WTS login |
| `DisplayReady` | provider → controller | Windows reported this session's IDD loaded |
| `Done` | provider → controller | Native connection `Close` callback flushed its bound durable receipt |
| `Failed` | provider → controller | Connection attempt failed or close could not be confirmed; inspect HRESULT in provider log |

It also creates one auto-reset `Global\AnyRemote.Session.{run_id}.{generation}.InputActivity` event. The exact target user can signal it and the provider can wait on it; neither permission grants session authority. The application host signals only accepted user-input activity. Bursts coalesce into one notification, and cancellation/Close always precede activity in the provider's fixed worker wait.

The coordinator also pre-creates the protected, empty `provider-close.json`. Before any connection callback, the provider opens and retains its writer handle. Only the actual native `Close` callback writes the run, generation, target and controller identity plus the provider process identity, then flushes the file before signaling completion. Recovery can verify this receipt after named events disappear; absent, partial or foreign records never prove disconnection. Callback logs are diagnostic evidence, not completion authority.

[`StartListen`](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocollistener-startlisten) admits incoming connections; the provider still requires the exact controller's explicit `Connect`. It does not wait for a separate service START notification, which was absent when this component was loaded into an already running service. Each manager and listener owns an independent, irreversible stop event from creation. Service STOP, manager uninitialization/destruction, and listener StopListen/destruction cancel their workers; a late START cannot revive them. Callback code only signals local events and never joins the outbound worker. Cancellation wins over simultaneous Connect, logon and activity, and is rechecked before `OnConnected` and after it returns, before `OnReady`. Once Windows has returned a connection callback, cancellation still requests `BrokenConnection` and waits for actual `Close`.

Before `Connect`, the provider waits for that explicit request or listener/manager retirement, revoke, or death of the retained original controller. The coordinator owns the installation and local preparation deadlines; a competing provider timeout must not expire during UAC consent. After `OnConnected`, logon confirmation is bounded to 45 seconds; waiting for `Close` after `BrokenConnection` is bounded to 30 seconds. A synchronous Windows COM call itself is not a hard deadline. `Ready` and `DisplayReady` do not prove a rendered frame. The coordinator independently rechecks the exact target identity and native remote-session state before admitting the host. Display geometry and fresh capture/presentation pixels are separate acceptance checks. A failed `BrokenConnection` or missing `Close` never sets `Done`.

Windows authentication must yield the configured SID. Enhanced reconnect selects the configured session from the offered set; it never chooses a different session merely because there is one candidate. Provider callbacks perform only local handle, token and argument checks: they never call WTS, because Windows invokes them while holding session locks. The worker checks the original WTS login before connection setup. `LogonNotify` requires a non-null token with the configured SID, session ID and original interactive authentication LUID, then signals an internal event and returns. The worker rechecks WTS login time/account and cancellation before signaling `Ready`. The fresh credential-authentication token is not confused with that original interactive token. A missing or different logon token fails closed. Default logon/session arbitration returns `E_NOTIMPL`. No research WebAuthn virtual-channel dependency, RDP audio, clipboard, drive or printer redirection is enabled.

## Build and explicit registration

```powershell
cargo build -p anyremote-windows-session-provider
./scripts/Install-WindowsSessionProvider.ps1 -DllPath C:\ProgramData\AnyRemote\Runs\RUN\anyremote_windows_session_provider.dll -Record C:\ProgramData\AnyRemote\Runs\RUN\provider-install.json
./scripts/Uninstall-WindowsSessionProvider.ps1 -Record C:\ProgramData\AnyRemote\Runs\RUN\provider-install.json
```

Registration commands require elevation, a new protected run directory, protected input files and a new record path. They refuse existing formal registration. They record exact ownership and return `restart_required`; they do not restart TermService, disable ordinary RDP, change logon policy, provision an account, import certificates, or delete input/evidence files. Windows can immediately load an enabled listener in a running TermService. The startup wrapper therefore waits for coordinator preparation and confirms the old service instance has retired before registering this run. If a service trigger already started a new instance, the wrapper accepts that instance and does not stop it after registration. Registering first and then restarting would abort the first connection attempt. Once its asynchronous worker starts, the DLL is pinned until the service process exits so the worker's final thread cleanup cannot execute in an unloaded module. Removing registration does not unload a DLL already held by TermService.

The callback log is bounded to 4096 events / 1 MiB per loaded provider module. COM ABI/out-parameter ownership, access descriptors, exact reconnect selection and malformed run identities are tested without registering the component or taking over a session. Native takeover/IDD and restoration require the isolated VM acceptance path.

[`GetLastInputTime`](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-getlastinputtime) reports milliseconds since the worker received the latest host activity notification, using a monotonic connection-relative clock. Before any notification, its baseline is connection creation. The callback only reads local atomic state; it performs no WTS call and does not wait on the worker. Notification scheduling can delay the recorded receipt relative to the original input, and ordinary queries/reset/cleanup do not count as user activity. This supplies RDS session-information queries without inventing system-uptime or constant activity values; Windows idle-policy behavior still requires separate acceptance.

Licensing accepts only the documented server-issued valid-client status used by the tested Windows client OS. It does not implement license issuance or claim Windows Server RDS licensing support.
