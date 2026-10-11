# Shell preview pixels over QUIC

An unpublished Windows experiment for presenting the remote taskbar preview panel
as pixels and returning pointer input to the remote Shell. The application remains
responsible for its original tabs and windows. The native three-tab panel has been
captured over QUIC; selecting the green tab and closing the blue tab reached the
source application. The client opens minimized and uses its own taskbar icon as
the preview entry point. It now also binds a real APP HWND/PID, displays that APP
in its main window, forwards its pointer input, and synchronizes native DPI and
focus. **The real-VM network probe passed native 100/200/150/200% DPI,
foreground changes, and restoration. Combined APP-window/taskbar user acceptance
is still pending.**
The earlier local hover integration passed a recorded-image VM UI test; earlier
real-source images came from a separate, larger client window. Neither establishes
the new integration. See
[the evidence report](../../docs/taskbar-preview-video.md) for the distinction.

## Capture and transport

UI Automation locates the selected taskbar button. A persistent source process
opens its actual Shell preview and follows WinEvent and Windows Graphics Capture
notifications. The verified Windows 11 panel belongs to Explorer's
`XamlExplorerHostIslandWindow`: its HWND covers 1920×1080, while its nontransparent
preview occupies about 650×158 pixels. WGC captures that HWND, then the source
validates and crops the alpha bounds near the selected taskbar button. It preserves
the panel's pixels and alpha. The current client presents them in its own
nonactivating layered popup, preserving transparent corners and shadows over the
local desktop. It does not rebuild titles, tab images, or close buttons.

Each BGRA frame is compressed independently with lossless LZ4 and sent with its
geometry and generation over one authenticated QUIC connection and one
bidirectional stream. This experiment does not use a video codec. A latest-value
slot replaces unsent frames while the previous write is pending; reliable bytes
already queued in QUIC cannot be replaced. No latency or bandwidth benchmark is
claimed by this functional test.

The client maps displayed pixels back to physical source coordinates. The source
checks the surface generation, window identity, geometry, and hit target before
starting a pointer gesture. Capture and UI refresh use notifications, not a
sampling timer. QUIC keepalive and idle deadlines only maintain or expire the
connection.

## Local taskbar integration

The public DWM customization APIs accept thumbnail bitmaps; they do not provide an
arbitrary interactive video surface inside Explorer's native preview panel.
`DWMWA_DISALLOW_PEEK` disables the full-size Peek view, not the taskbar preview
panel. See Microsoft's [DwmSetIconicThumbnail documentation](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmseticonicthumbnail)
and [DWMWINDOWATTRIBUTE documentation](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwmwindowattribute).

The experiment therefore uses a separate local popup. UIA validates this client's
own AppID taskbar button before placing an almost transparent input window
(`alpha=1` out of 255) over that button. This hover shield keeps Explorer's default
preview from competing with the remote panel. It does not cover unrelated
application buttons or modify Explorer. An earlier approach hid the shield on
button-down and injected that event at the unchanged pointer position. Two
stricter VM runs showed that the first click did not restore the
window, despite successful input injection. That handoff has been removed.

The shield now handles a complete left-button gesture and directly restores,
activates, or minimizes its own client window. Moving outside the button or
dragging beyond the system threshold cancels the gesture. Right-click opens this
client window's standard system menu. VM tests confirmed first-click restore and
foreground activation, second-click minimize, and system-menu display/dismissal.
They do not reproduce Explorer's Jump List,
Shift/middle-click new-instance behavior, or taskbar drag reordering. No synthetic
button event is handed off to Explorer by this path.

The popup is positioned above the button and scaled for the local DPI. Leaving
the button, popup, and connecting gap closes it; an external click or an actual
foreground-window change also requests cancellation. With a bound APP, the main
window shows its actual captured pixels and forwards pointer movement and the
left button. Without a bound APP it remains a read-only preview diagnostic.
Its title changes from **AnyRemote - Taskbar Video Preview** to
**AnyRemote — source window title**. The old **Open preview** button has been removed. This
adapter currently supports the primary display's bottom taskbar. Secondary,
vertical, or automatically hidden taskbars are outside the tested scope.

## Bound APP, native DPI, and focus

`-TargetWindow` and `-TargetPid` identify the actual APP root; `-AppId` identifies
its remote taskbar group. The source verifies HWND/process/thread identity and
captures the APP separately from Explorer's preview. The local main window and
hover popup operate the same source instance. Registered virtual taskbar tabs
are not treated as independent WGC surfaces. This client currently forwards only
pointer movement and left-button input: keyboard, IME, and wheel input are not
implemented here.

The client reports its APP window's actual DPI. With `-RemoteDisplay`, the source
requests that DPI on display path 0 of its current private remote IDD session.
Explorer and the PMv2 fixture receive the native DPI change; the fixture scales
its window, controls, and fonts. This does not change Host display settings or
the VM's ordinary console settings. 96/144/192 DPI correspond to 100/150/200%.
The status line reports Local / APP / Shell DPI, and the source rejects mismatched
frame geometry. An accepted display IOCTL is not proof that a new frame is ready.
The client fits matching-DPI APP frames at their source pixel size, bounded by the
local work area. It tracks both DPI and fitted pixel size: `GetDpiForWindow` can
change before the APP processes `WM_DPICHANGED`, so the final geometry must trigger
another fit. Once source geometry is stable, local user resizing is preserved.

The popup is placed using the primary taskbar's DPI and the source Shell DPI.
If the APP carrier and primary taskbar use different monitor DPIs, one private
source monitor cannot match both: the current request follows the carrier and
the popup may still be rescaled. Mixed-monitor DPI acceptance is outside this run.

Focus requests have increasing sequence numbers. Source `focus_ack` confirms the
settled request; `focus_revision` reports observed remote focus changes. The
client distinguishes its acknowledgments from independent remote changes, checks
local state before applying received focus, and suppresses the corresponding
local activation echo. A reconnect begins after the received acknowledgment.
Local blur cancels owned pointer gestures and requests real source deactivation;
an offscreen activatable helper receives the source foreground. No fake
`WM_KILLFOCUS` is sent. Native foreground transitions may be asynchronous or
rejected; acceptance checks the observed result, not just the API request.
Host foreground changes to an external window remain subject to Windows policy;
the client reports observed denials. UIAccess in the remote VM does not grant
the local client unconditional permission to take the Host foreground.

`-UiAccess` is a VM-only laboratory launcher for this source's foreground-control
capability. The current guest manager runs as elevated AnyRemoteLab in session 0.
The launcher creates a temporary SYSTEM scheduled task, obtains the ordinary
interactive user's token through WTS, and enables UIAccess on a duplicate. It
verifies the user, session, integrity level, and executable hash before resuming
the source as that ordinary user. No certificate store, UAC policy, or account privilege is
changed. Production use of UIAccess needs the supported trusted code signature,
`uiAccess="true"` manifest, and protected installation directory, and must meet
Microsoft's stated applicability requirements; signing alone is not sufficient.
See [Microsoft's UIAccess requirements](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview).
The token helper is not a production deployment design.

On disconnect or source stop, the source cancels gestures, releases its temporary
foreground helper, and restores the private display's initial DPI. Before sending
its initial state, a reconnect waits for previous cleanup and publication of the
restored snapshot. State events wake this gate directly, without polling or a
fixed delay. The handshake deadline bounds failures; source stop wakes and rejects
connections. Commands are rejected while restoration is incomplete. The separate session controller
then returns the session to the console and restores its anchor's saved state.

The real-VM `window_probe` passed native 100/200/150/200% DPI, focus changes,
and restoration. Its evidence is
`artifacts/shell-preview-20261011/window-probe-714b11181cfb4597a4252767f5813677/`:
`result.json` has `passed=true`, no restoration errors, and no test error.
Every step retained APP PID 5152 and HWND 524638.

| Step | Observed APP and Shell state |
| --- | --- |
| Initial and requested 96 DPI | Both 96 DPI; valid 566×313 APP frame |
| 192 DPI | Both 192 DPI; valid 1138×629 APP frame |
| 144 DPI | Both 144 DPI; valid 852×471 APP frame |
| 192 DPI again | Both 192 DPI; fresh valid 1138×629 APP frame |
| Inactive, active, inactive | Actual foreground switches between helper HWND 1049654 and APP HWND 524638; acknowledgments 1/2/3 |
| Restore | Both 96 DPI, valid 566×313 frame, original APP active; acknowledgment 4 |

Each step has a JSON record and captured BMP. Source evidence under
`artifacts/shell-preview-20261011/2787bdfd54dc48e39e4d684cdcab0a09/` includes
`run.json`, verifying source PID 9268 in session 1 with actual `ui_access=true`
and `elevated=false`. Its `geometry.jsonl` records all four native foreground
operations as accepted, followed by actual foreground confirmation.

The static-window test exposed a WGC growth issue: after discarding a clipped
frame, `Recreate` alone could leave the pool empty until another content change.
Closing the session and creating another on the same pool returned
`E_UNEXPECTED`. The incomplete-growth path now replaces both pool and session,
rebinds frame notifications, and preserves capture settings, the item, and GPU
device. The trace confirms two successful pool replacements followed by complete
static-window frames. No refresh timer was added. Temporary library diagnostics
have been removed; the experiment's own geometry log remains. Source deployment
`8fbbf413eb044712b0881dcf08008b55` passed the full probe again without those library
diagnostics. Its result is
`artifacts/shell-preview-20261011/window-probe-b374f87dd4464d6b94c8af1b0b049433/result.json`;
`window-probe-final.json` records exit 0.

Additional final evidence under `artifacts/shell-preview-20261011/`:

| Check | Result and evidence |
| --- | --- |
| Actual APP pointer input | Down/up at `(93,260)` in `app-click-ab62838343104bd09fe5f961d01d2a87/10-app-click-input.json`; independent `app-click-source.jsonl` records `oracle_reorder`, PID 5152, sequence 63 |
| Preview after APP input | `8fbbf413eb044712b0881dcf08008b55/preview-after-app-click/frame.json` records a fresh 650×160 native `XamlExplorerHostIslandWindow` panel; `preview-final.json` records exit 0 |
| Real capture ownership | `capture-ownership-test.txt`: `frame_outlives_capture_and_preserves_complete_pixels` passes across resize, source closure, and capture release |
| Local window focus with simulated source | `window-focus-ui-latest.json`: local/remote gain/loss, merged acknowledgment and independent changes, and no-echo checks pass; guest run `acceptance-94e9b0f400a64887a396802875a4ddeb`, `closed=true` |

The click probe deliberately reports `source_action_verified=false`: a fresh
frame alone does not prove an action. The separate source log establishes the
button action above. The focus UI fixture uses actual local windows with
simulated source state, so it establishes client ordering separately from the
real-VM network probe. Workspace checks, 20 shell-preview tests, one tab-fixture
test, strict Clippy for all targets, and capture-crate package verification pass.
Combined Host user acceptance remains pending.

The delivered source `08c2459758cf4ad2a86133352f4203a3` passed the complete DPI/focus
probe again: `window-probe-delivery.json` records exit 0 and
`window-probe-f75db40eb52a432782629677b47a4ca2/result.json` passes without restoration
errors. The PMv2 observer in `host-window-ready.json` confirms client PID 9928
restored and visible as **AnyRemote — AnyRemote VM Tab Source**, at 192 DPI with a
1154×709 physical client area. `host-connected-source.jsonl` confirms the same
source APP PID 5152 at 192 DPI, a 1138×629 frame, and inactive focus acknowledgment
5. These are delivery-time readiness snapshots under the evidence directory above;
combined taskbar/APP user acceptance remains pending.

## Start the experiment

From the repository root, with the existing App Sandbox `ANYREMOTE-LAB` VM and its
management channel running, plus the previously deployed lab provider/remote IDD
and the research text-fixture binary. For a fresh private-display session:

```powershell
cargo build --release --manifest-path experiments/taskbar-tabs/Cargo.toml --target-dir experiments/taskbar-tabs/target --bins
./experiments/shell-preview/Session.ps1 -Start
./experiments/shell-preview/Start-Fixture.ps1
$fixture = Get-Content artifacts/shell-preview-20261011/fixture.json -Raw | ConvertFrom-Json
./experiments/shell-preview/Start-Demo.ps1 -Build -TargetWindow $fixture.hwnd -TargetPid $fixture.pid -RemoteDisplay -UiAccess
```

Reuse this experiment's active `session.json` instead of starting another session.
`Session.ps1` creates a new text-fixture anchor for the existing SessionOnly
provider wrapper and backs up the original shared `fixture.json` bytes.
`Start-Fixture.ps1` starts the separate PMv2 three-tab APP and replaces only its
previously recorded fixture after checking PID and creation time. The local
record supplies the current target identity; do not copy a historical HWND/PID.

The default target is the taskbar button whose UIA AutomationId is
`Appid: AnyRemote.Lab.Tabs.Source`. Its source fixture must already be running in
ordinary user session 1. `Start-Demo.ps1` does not create it. Use
`-AppId 'Appid: <identity>'` to select another published taskbar
button, `-GuestAddress` / `-Port` for its direct network endpoint, or `-SessionId`
to select the existing interactive session. Omitting all four APP/display/access
options retains the older preview-only experiment, without the new integration.

The default endpoint is `192.168.42.2:48765`. Window capture is the default.
`-Monitor` selects monitor cropping only for a non-island panel: XAML islands still
use HWND capture because monitor pixels do not retain the transparency needed to
identify their preview bounds. Monitor fallback has not been established as
necessary or correct by this run. `-NoClient` deploys and starts the source without
opening a Host window. A process-start receipt only confirms process creation;
the client must establish the authenticated QUIC connection and receive the panel
to establish readiness.

Every deployment creates a unique child directory under
`artifacts/shell-preview-20261011/` and
`C:\AnyRemoteLab\shell-preview-20261011\`. It generates a fresh TLS certificate,
private key, and 32-byte random token encoded as hexadecimal text. The
executable, certificate, key, token, and any selected VM launcher are copied into
that guest run directory.
The certificate is pinned by the client; no certificate is installed into a trust
store. Treat the token and private key as credentials and keep the ignored artifact
directories out of commits.

The launcher uses the management channel to prepare the directory and a VM firewall
rule, then starts the source once with the ordinary lab user's token, optionally
with the explicitly selected VM-only UIAccess capability. Subsequent
viewing and pointer input use direct QUIC. The firewall rule is limited to that
source executable, UDP port, and the Host address chosen by `Find-NetRoute`.
No Host firewall configuration is changed. The lab management scripts are runtime
deployment helpers, not application transport dependencies.

## Reopen and clean up

Closing the client leaves the source and APP running; connection cleanup restores
the source's temporary focus and private DPI changes. Reopen using its recorded certificate
and token without generating a new identity or starting another guest process:

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Reopen
```

The latest record is `artifacts/shell-preview-20261011/demo.json`; every run also
retains its own `run.json`. Select either explicitly with `-Record <path>`.
`-Reopen` refuses to launch a second client when that record's client is still alive.
A normal new deployment stops only the prior source and client identified by the
selected record, checking process creation time and executable path first.

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Stop
./experiments/shell-preview/Session.ps1 -Stop
```

Run the source stop successfully before the session stop. `Start-Demo.ps1 -Stop`
closes that recorded Host client and signals the guest source's unique
named stop event. The source cancels its gestures on its input thread, restores
focus/private display DPI, releases
capture resources, records `shutdown_complete` with `pressed=false`, and exits.
For a live recorded source, the launcher waits up to ten seconds and checks this
acknowledgment before deleting its uniquely named VM firewall rule and both
machines' run key/token. It does not force-kill a guest source that fails to
confirm shutdown; it stops cleanup and retains the run for inspection or retry.

`Session.ps1 -Stop` uses `artifacts/shell-preview-20261011/session.json` to stop
the exact SessionOnly run. It verifies provider, APP, and policy restoration,
returns session 1 to the console, closes only the matching anchor, and restores
the shared fixture record from its exact saved bytes with a hash check. It keeps
the backup and record if restoration is not confirmed. The three-tab APP remains
the same instance; the two stop commands have different resource ownership.

Completed session cleanup is archived in
`artifacts/shell-preview-20261011/session-ffe9949a167340c6a8d2c8c5c2ecb498/session.json`.
It records `state=stopped`, successful provider DLL and APP restoration, no cleanup
errors, and `fixture_restored=true`, `anchor_closed=true`, `cleaned=true`.
The original fixture bytes were restored against baseline SHA-256
`5BAF315EA43F6A7F3F8D19F0FA8BB5F509214A818EF46966E0AEBA935F2F4AA9`.
Use this per-run archive for evidence because a new session replaces the top-level
`session.json` entry point.

Logs, public certificate, executable, and records are kept for inspection. The
launcher never recursively removes directories or stops other lab applications.
After successful `-Stop`, create a new run instead of reopening revoked
credentials. If deployment fails, use the saved record to inspect and clean up
partial work. An unknown management outcome is not evidence that the operation
did not execute.

## Acceptance and boundaries

Hover this client's taskbar icon, then move into
the popup and select an item. The remote Shell handles its hover effect, tab
selection, and close button. Move outside the popup/button region to dismiss it;
external clicks and foreground changes also close it. The source application must expose a real taskbar group;
the source launcher does not create the fixture. Closing a tab changes that source
application's state, so the original three-tab example may later show fewer tabs.

For the new bound-APP path, verify the following in order:

1. Select another remote thumbnail. The local APP carrier should show that same
   source instance and receive focus; selecting the already-selected item is also
   an acceptance case.
2. Click a real APP button in the carrier, switch to another local window, and
   return with one click. Check the remote action, actual blur, first-click
   delivery, and absence of retained pointer presses.
3. Activate and deactivate the source APP directly in its VM session. Check the
   corresponding local focus, and rapidly switch both ways to expose stale ACKs
   or unwanted focus echoes.
4. Check Local / APP / Shell DPI and native fixture font size. Use the network
   probe below for 100/150/200% coverage without changing Host display settings.
5. Close and reopen the client, confirming DPI/focus cleanup and the same source
   instance. Stop source before session and check both restoration records.

These steps are the remaining Host user acceptance. The native DPI/focus and APP
pointer probes and local focus UI tests above have passed within their stated
scope; earlier hover evidence alone does not establish the combined behavior.
With the single client closed and the
source still running, run the network probe from the repository root:

```powershell
cargo build --release --manifest-path experiments/shell-preview/Cargo.toml --target-dir experiments/shell-preview/target --example window_probe
$run = Get-Content artifacts/shell-preview-20261011/demo.json -Raw | ConvertFrom-Json
$probeOut = Join-Path $run.directory ('window-probe-' + [Guid]::NewGuid().ToString('N'))
& ./experiments/shell-preview/target/release/examples/window_probe.exe $run.connect $run.certificate $run.token_file $probeOut
```

Require `result.json` to contain `passed=true` and no restoration errors; inspect
each step's actual APP/Shell DPI and captured BMP geometry too. The ten-second
step deadline bounds a diagnostic failure and does not pace normal frames.

VM evidence covers the three-tab image, green/red selection, blue/green close,
rapid panel reopen with a new generation, stale-generation rejection, drag-out
release, disconnect while pressed, transparent-pixel rejection, and safe source
shutdown while a close button is held. The cancellation cases produced no extra
source activation or close. These were protocol probes against the real Shell,
and the recorded Host screenshot shows the previous standalone display window.
They do not establish the new taskbar hover shield or its local window controls.
The VM UI suite passed exact button anchoring, nonactivating popup display,
click-down/up forwarding, release outside with negative coordinates and `Blur`,
leave dismissal, first-click restore/foreground, second-click minimize, reentry,
20 rapid clicks with 40 strictly alternating edges, and the local system menu's
display/dismissal. The fixture closed and the left button was released. Its
record is `artifacts/shell-preview-20261011/hover-acceptance-latest.json`; the guest
run is `C:\AnyRemoteLab\shell-hover-20261011\acceptance-903dae21597441aca82c7576acdee5f3`.
The inspected `artifacts/shell-preview-20261011/hover-ui.png` shows the popup above
the client's button with transparent corners. That earlier hover revision had
eight passing unit tests and strict Clippy for all targets. This historical count
does not establish the new APP/DPI/focus tests. Host user acceptance remains pending.

`examples/hover_fixture.rs` isolates the local UI lifecycle inside `ANYREMOTE-LAB`.
It reads a saved top-down BGRA preview BMP and a new log path, publishes that
recorded image on `Open`, and records the client's commands. It does not connect
to a source or inject input into the remote Shell. This avoids feedback from the
source moving the same desktop's pointer while testing hover, dismissal, and
button behavior. Results from this fixture only establish local client UI
behavior; they cannot prove fresh capture, QUIC delivery, or source tab actions.
The repeatable [Test-HoverFixture.ps1](Test-HoverFixture.ps1) harness runs only
inside `ANYREMOTE-LAB` ordinary interactive session 1, after deploying the fixture
and its BMP. It moves the VM pointer and restores it on completion; it does not
operate the Host pointer. The harness's bounded observation waits are diagnostic
checks, not client frame or input timers. The passing record above uses this
recorded-image fixture, separately from the earlier real-source protocol tests.

The probe's bounded observation after a click waits for Explorer to process the
input before examining the independent fixture log. Its `--observe-ms` and
`--hold-until-stopped` modes are diagnostic controls, not runtime frame timers.

- The preview panel belongs to the remote Shell. A virtual tab is not necessarily
  a capturable HWND; the panel must actually be displayed on the remote desktop.
- On the tested Windows 11 build, HWND WGC includes the native three-tab panel and
  its DWM thumbnail content. This proves this panel, not every Shell popup or
  Windows build. Modern Edge tabs, Jump Lists, and UAC are not tested here.
- Discovery currently targets the primary `Shell_TrayWnd` with a bottom taskbar.
  The alpha crop uses an explicit near-button bound. It is a scoped lab adapter,
  not a general classifier for every Explorer-owned XAML island.
- Monitor cropping can include whatever is visibly composed in that rectangle.
  It does not expose hidden tab contents and must follow panel movement and input
  coordinates. This experiment does not grant arbitrary full-desktop control.
- UIA identifies the taskbar button; pixels carry the panel contents. The transport
  still needs surface lifetime and geometry metadata to reject stale input.
- Input uses the selected remote session's real pointer. This is an exclusive
  interaction with that remote desktop, not an independent virtual pointer.
- The source is persistent so opening, interacting with, and dismissing the panel
  does not repeatedly launch interactive diagnostic processes. Shell hover delays
  remain native Shell behavior; deployment deadlines are only failure bounds.
- This is a lab client, not the formal AnyRemote client. Its taskbar popup is an
  application-owned layered window, not an injected native Explorer preview.
  Its local taskbar button controls only this client window; Jump Lists,
  Shift/middle-click new instances, and drag reordering are not supported.
  The launcher does not change taskbar grouping preferences,
  pinned applications, or the original application's published tab model.
