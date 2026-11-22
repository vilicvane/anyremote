# Windows remote display driver

This UMDF 2.25 / IddCx 1.4 component supplies displays only for Windows sessions owned by the formal AnyRemote protocol provider. It is a separate WDK build, not a Cargo library. Its lifecycle derives from Microsoft's IddSampleDriver; retain the MS-PL notice in [THIRD-PARTY.txt](THIRD-PARTY.txt). The workspace's MIT license does not replace that notice.

The driver uses hardware ID `AnyRemote_RemoteDisplay`, service/DLL `AnyRemoteRemoteDisplay`, interface `{C50F9CB7-9A82-4EC7-A83E-29DF11750D92}`, and new monitor container IDs. These differ from every old lab component. No console device is created by installation: Windows creates the remote display instance when the provider connects.

The coordinator assigns the target user’s Host a single remote display, initially 3840×2160 at 120 Hz and 100% scaling. For an attached APP, the Host uses the current DPI when it already matches the client. If it can restore the original scale, it can request a standard 100–500% scale on that adapter. Windows may override the hint. The Host verifies the actual monitor DPI, the window geometry and a frame from a new capture before completing the viewport request. In the 128 DPI VM test, the Host selected 125% and the APP rendered at 120 DPI. All windows on the monitor share its scale. [Client contract](../../docs/windows-client-integration.md) · [VM results](../../docs/windows-session.md#app-视图与源显示器-dpi)

The driver can also accept a layout containing up to four horizontal displays with independent scales. Allocating a display per APP remains future work in the product. The existing Windows research used two QUIC clients and separate display paths to validate that configuration. [Research evidence index](../../docs/research-reference.md)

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

The 2026-10-24 tests distinguish two environments. Windows 26300.9457 / 26H2 accepted this driver, created the remote session's 3840×2160 display and delivered frames; a matching ordinary-user host and QUIC client passed real presentation/input and reconnect checks. Windows 26300.9711 / 26H2 failed before display creation: matching IddCx WPP reports `DXGK_FEATURE_EXCLUSIVE_ENGINE_ACCESS_INTERFACE not enabled in OS` at `adapter.cpp:260` (`0x80004005`). Its exception path returns `STATUS_SUCCESS` with a null adapter; the driver's null-handle guard prevents further use but does not fix that OS path. No pending reboot was observed. Both IddCx binaries report 10.0.26100.4202 but have different sizes and hashes, so their symbols must be matched separately. The comparison does not establish a single Windows update as the only causal difference. See [session validation and bounded WPP collection](../../docs/windows-session.md#当前验证结果与-idd-边界2026-10-29) for the evidence boundary and the standard diagnostic entry point.

A matched follow-up using the final components and an active, unlocked login reproduced the same failure. Exact system symbols and live queries identify a Windows feature-state mismatch across the GPU-PV host and guest: the guest's new IddCx restriction requires an OS interface whose global capability query defers to the disabled host state. See the [initialization investigation](../../docs/windows-idd-initialization.md). This does not justify removing required remote-driver flags or adding private OS feature overrides to the driver or installer.

On 2026-10-29, the approved guest-only override disabling feature 58945678 allowed ANYREMOTE-LAB's `run-02` to reach Ready with this unchanged driver. Native geometry was 3840×2160; the ordinary-user host passed six APP/pixel/input/reconnect/close checks. Actual Shift release, coordinator Return/Stop, matching provider Close, Complete session restoration, and APP survival with the same process identity and token after host exit were also verified. This used software encoding and QUIC loopback inside the VM. It validates that bounded lab workaround, not a Windows repair, hardware encoding, or cross-machine transport. Host configuration and production driver/installer behavior were unchanged. Evidence, preserved initial test-helper failures and the separate `attempt02` results are documented in the [investigation](../../docs/windows-idd-initialization.md#绕行后的实际验收2026-10-29).
