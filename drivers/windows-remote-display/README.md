# Windows remote display driver

This UMDF 2.25 / IddCx 1.4 component supplies displays only for Windows sessions owned by the formal AnyRemote protocol provider. It is a separate WDK build, not a Cargo library. Its lifecycle derives from Microsoft's IddSampleDriver; retain the MS-PL notice in [THIRD-PARTY.txt](THIRD-PARTY.txt). The workspace's MIT license does not replace that notice.

The driver uses hardware ID `AnyRemote_RemoteDisplay`, service/DLL `AnyRemoteRemoteDisplay`, interface `{C50F9CB7-9A82-4EC7-A83E-29DF11750D92}`, and new monitor container IDs. These differ from every old lab component. No console device is created by installation: Windows creates the remote display instance when the provider connects.

The current coordinator uses the driver's default single 3840×2160 display at 120 Hz and 100% scaling. The driver retains bounded internal control requests for up to four horizontal displays and independent 100–500% scaling, but a formal user-mode topology controller, APP display allocation and client-driven DPI are not integrated in this stage. These vendor-specific requests are not part of `anyremote-windows-session`. A future private session-host display controller should own complete topology updates before a reusable public API is considered. An accepted control request would confirm only the submitted configuration, not observed DPI: consumers must still verify native geometry and fresh captured pixels.

The interface permits authenticated callers, but the driver impersonates each request at identification level and requires its token session ID to match the exact `SWD\REMOTEDISPLAYENUM\ANYREMOTE_REMOTEDISPLAY&SESSIONID_...` device. SYSTEM in session 0 is not a bypass. The controller must issue display requests from the target session. Unsupported request size/version, monitor index and scale fail explicitly. Whole-topology updates and individual scale updates share one native lock.

There is no screenshot dump or experimental phase probe. Swapchain consumption is driven by the OS surface-available event. WGC/video transport remains outside the driver. Bounded driver diagnostics go to `C:\ProgramData\AnyRemoteRemoteDisplay\driver-{pid}.jsonl` if the installer/operator has provisioned that location with the intended ACL; failure to log does not affect the driver.

```powershell
./scripts/Build-WindowsRemoteDisplay.ps1 -OutDirectory artifacts/windows-session-20261023/driver -WdkRoot PATH_TO_WDK -SignThumbprint CERTIFICATE_THUMBPRINT
./scripts/Install-WindowsRemoteDisplay.ps1 -PackageDirectory C:\ProgramData\AnyRemote\Packages\RUN\driver -Record C:\ProgramData\AnyRemote\InstallRecords\driver-RUN.json
./scripts/Uninstall-WindowsRemoteDisplay.ps1 -Record C:\ProgramData\AnyRemote\InstallRecords\driver-RUN.json
```

Create the protected `InstallRecords` parent before installation. Keep the driver
record outside a future session run directory: session startup requires that run
directory not to exist yet.

The build checks WDK/SDK paths, compiles with `/W4 /WX`, validates the INF/catalog and emits a hash manifest. Signing uses an explicitly supplied existing certificate; no trust stores or signing policy are modified. An unsigned local build is useful for build validation but is not installation proof. Production driver signing/distribution remains a separate release step.

The elevated installer stages one new exact package using SetupAPI, records its published OEM INF, and refuses an existing identical package. Uninstall verifies the recorded INF hash and never forces removal of a driver in use. Neither command restarts sessions, services, or the machine. Preserve the record and stop the owned remote connection before uninstalling. Old research driver packages are untouched.

The 2026-10-24 tests distinguish two environments. Windows 26300.9457 / 26H2 accepted this driver, created the remote session's 3840×2160 display and delivered frames; a matching ordinary-user host and QUIC client passed real presentation/input and reconnect checks. Windows 26300.9711 / 26H2 failed before display creation: matching IddCx WPP reports `DXGK_FEATURE_EXCLUSIVE_ENGINE_ACCESS_INTERFACE not enabled in OS` at `adapter.cpp:260` (`0x80004005`). Its exception path returns `STATUS_SUCCESS` with a null adapter; the driver's null-handle guard prevents further use but does not fix that OS path. No pending reboot was observed. Both IddCx binaries report 10.0.26100.4202 but have different sizes and hashes, so their symbols must be matched separately. The comparison does not establish a single Windows update as the only causal difference. See [session validation and bounded WPP collection](../../docs/windows-session.md#当前验证结果与-idd-阻断2026-10-24) for the evidence boundary and the standard diagnostic entry point.
