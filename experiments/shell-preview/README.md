# Shell preview pixels over QUIC

## Research client integration — 2026-10-12

The new integration attaches the taskbar popup to the existing research
`anyremote-app-client` window. It reuses that client's APP video, keyboard, IME,
pointer input, layout and native chrome instead of introducing another main
viewer. This is still a research Demo, not a completed product client. **The
integrated launcher has received APP video at a matching 192 DPI, 1600×1000
viewport, and completed the initial input handoff. Subsequent user testing still
showed inactive content during clicks and three gray loading thumbnails. The
source fixture's thumbnail submission now passes real Shell and 96-to-192 DPI
checks, but click-time inactive remains, so integrated interaction acceptance
has not passed.** Earlier results below belong to
the standalone experiment and do not establish this integration's correctness.
Use this integrated entry for APP testing; retain the standalone client only for
isolated capture, input and focus diagnostics.

The research APP host owns APP capture/encoding, ordinary APP input, resize and
remote display DPI. The auxiliary `shell-preview source --external-app` is bound
to the same HWND/PID. It observes APP metadata and focus, and captures and controls
only the native Shell preview. It does not capture APP pixels, rejects APP pointer
and DPI commands, and never restores a DPI setting it did not own. Its reported
`source_dpi` comes from the live remote Shell. Both sources use the existing
remote session and APP instance; the launcher does not create or stop either.

Input ownership crosses the two connections explicitly. Before the popup or
focus controller takes control, the APP client suspends conflicting input,
cancels local composition/gestures, and waits for its APP channel's cleanup ACK.
The popup then uses its own ordered command stream. `Barrier { request }` publishes
`input_ack` only after preceding commands have run on the source input thread.
Opening waits for a new barrier so an old preview snapshot is not displayed.
Returning control requires a fresh barrier ACK, `pointer_pressed=false`, and
settled focus; an old unpressed snapshot is insufficient. A lost or failed
handoff closes the integrated viewer rather than allowing both controllers to
send input, even if the Shell already owns input and no boundary callback is
pending. A barrier alone does not prove asynchronous Shell activation finished.
When preview retirement and final APP focus share the last snapshot, the
attachment replays deferred focus after releasing the pointer without waiting
for another frame. It retains alpha presentation, the local shadow and the
timer-free convex hover corridor from the existing preview component.

See [`docs/taskbar-preview-video.md`](../../docs/taskbar-preview-video.md) for
runtime evidence and remaining acceptance. This VM currently uses software H.264
encoding; the first viewport request also hit its existing five-second deadline
before a successful reconnect. Neither hardware encoding nor reliable cold
startup is claimed by the successful connection.

[`Export-ResearchAdapter.ps1`](Export-ResearchAdapter.ps1) generates a client-only
snapshot in `research/crates/shell-preview-adapter`. The research repository builds
from that local snapshot and registry dependencies, with no build dependency on
the adjacent formal repository. Update the experiment first, then export and
rebuild the research binaries; `snapshot.json` records source and copied-file
hashes. See the snapshot's README for the generated-file boundary.

Prepare binaries from the formal repository root:

```powershell
./experiments/shell-preview/Export-ResearchAdapter.ps1
cargo build --release --manifest-path experiments/shell-preview/Cargo.toml --bin shell-preview
cargo build --release --manifest-path research/Cargo.toml --bin anyremote-app-host --bin anyremote-app-client
cargo build --release --manifest-path research/Cargo.toml --example quic_identity
cargo build --release --manifest-path research/Cargo.toml -p anyremote-window-agent --lib
```

With the owned remote Session 1 active and a current fixture record:

```powershell
$fixture = Get-Content artifacts/shell-preview-20261011/fixture.json -Raw | ConvertFrom-Json
./experiments/shell-preview/Start-IntegratedDemo.ps1 `
  -TargetPid $fixture.pid -TargetWindow $fixture.hwnd `
  -ExpectedExecutable $fixture.exe -NoClient
./experiments/shell-preview/Start-IntegratedDemo.ps1 -Reopen
./experiments/shell-preview/Start-IntegratedDemo.ps1 -Stop
```

The launcher checks the target HWND/PID/executable and existing session, creates
fresh network identities, and writes
`artifacts/shell-preview-integrated-20261012/<run-id>/run.json` plus a latest-record
pointer at `demo.json`. Use `-Record` to select another pointer. `-NoClient`
prepares the two sources; omit it to also open the research client. Its default
video settings are QP 18, 24 Mbit/s and 60 FPS, with Passkey disabled for this
fixture. The popup stream remains lossless LZ4, separate from the APP video codec.
`-Stop` only cleans up processes/resources identified by this run, after input
cleanup; it leaves the target APP and shared session alive. Stop a previous
standalone source explicitly using its own record before starting this run.

The [native focus control](../../artifacts/shell-preview-20261011/c7741c0dc6a7483d8693aa45f6589c4b/native-focus-control-findings.md)
also clarifies the remaining visual boundary. With no forwarding client or QUIC
commands, pressing a native preview moved foreground from the APP to Shell, then
through the tab proxy back to the APP after release. The fixture logged
`WM_ACTIVATE=false` during that native gesture. The focus-mirroring fix avoids a
corresponding unnecessary local activation flicker; it cannot guarantee that the
APP's captured nonclient area or custom drawing never renders inactive pixels.
The native control ran at 96 DPI, and the earlier forwarded logs lacked
timestamps, so it does not quantify any added transport delay.

## Earlier standalone experiment

An unpublished Windows experiment for presenting the remote taskbar preview panel
as pixels and returning pointer input to the remote Shell. The application remains
responsible for its original tabs and windows. The native three-tab panel has been
captured over QUIC; selecting the green tab and closing the blue tab reached the
source application. The client opens minimized and uses its own taskbar icon as
the preview entry point. It now also binds a real APP HWND/PID, displays that APP
in its main window, forwards its pointer input, and synchronizes native DPI and
focus. **The real-VM network probe passed native 100/200/150/200% DPI,
foreground changes, and restoration. The final three-tab Host acceptance also
passed: the user confirmed that the popup opens and can be operated.**
Subsequent user testing reported a blurry popup and unresponsive clicks. The
expired-session DPI failure was fixed, and the user confirmed clear text. Clicks
were then traced to incorrect hit testing in the client hook. The fixture also
needed to activate its parent after tab selection. With these fixes, the third
Host test passed; this does not establish compatibility with every APP or Shell UI.
The user then reported unclear tab selection feedback, a brief inactive state,
harsh popup edges, and premature dismissal on diagonal pointer travel. Those
follow-ups are separate from the earlier click acceptance.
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
nonactivating layered popup, preserving the captured alpha over the local desktop.
An independent input-transparent window supplies a soft local shadow from that
alpha outline. This is client decoration, not a recovered remote DWM shadow.
Native desktop comparison matched every opaque source pixel exactly and all
composited channels within 2/255; no wide native panel shadow was found in the
checked surrounding regions. It does not rebuild titles, tab images, or close buttons.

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

The keep-open region is the convex hull of the taskbar button and popup. It lets
the pointer travel diagonally to either end without a grace timer. It does not
expand clickable pixels: input still requires the actual popup hit test. The
small wedges beside the button also keep the panel open; external clicks and
foreground changes dismiss it.

Remote focus reports distinguish actual activation from a transient NULL or
invisible same-process tab proxy. Transitions do not acknowledge focus requests
or make the client briefly switch away. Input still requires real family focus;
unrelated visible windows in the same process are not enrolled. Native events
settle the transition, without a polling or debounce timer. Raw video remains an
honest capture of the remote application's rendering.
The exact Shell HWND/PID/thread validated for a successful preview DOWN is also
tracked while Shell completes that click. UP or local preview retirement cannot
end this asynchronous handoff early. Native hide, completed foreground departure,
identity changes, explicit APP focus requests and disconnect bound its lifetime;
other Explorer windows are never treated as the selected preview.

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
real-VM network probe. At that stage, workspace checks, 20 shell-preview tests, one tab-fixture
test, strict Clippy for all targets, and capture-crate package verification pass.
Host acceptance was pending at that stage; see the final result below.

The delivered source `08c2459758cf4ad2a86133352f4203a3` passed the complete DPI/focus
probe again: `window-probe-delivery.json` records exit 0 and
`window-probe-f75db40eb52a432782629677b47a4ca2/result.json` passes without restoration
errors. The PMv2 observer in `host-window-ready.json` confirms client PID 9928
restored and visible as **AnyRemote — AnyRemote VM Tab Source**, at 192 DPI with a
1154×709 physical client area. `host-connected-source.jsonl` confirms the same
source APP PID 5152 at 192 DPI, a 1138×629 frame, and inactive focus acknowledgment
5. These are delivery-time readiness snapshots under the evidence directory above;
combined taskbar/APP acceptance was pending at that stage; see below.

## Regression investigation after user testing

At 21:02 on 2026-10-11, the old SessionOnly controller's one-hour lease expired
and returned the session to the console. `user-popup-failure-source.jsonl` shows
the actual APP/Shell at 96 DPI while the client remained at 192 DPI. The 650×158
preview was therefore displayed at 1300×316, explaining the larger, blurred
image. Earlier delivery snapshots do not establish the session's later state.

The session now uses an explicitly stopped controller lifetime with no expiry.
`Session.ps1 -Status` verifies the exact controller process and thread, its
ownership, the task's unlimited execution setting, the session state, and the
matching remote IDD interface instead of trusting a saved `active` flag. Loss of
the dedicated session cancels source input and publishes an `unavailable`
terminal state with cleared pixels. The client clears both views, stops input,
and retains the reason after disconnect. A QUIC test verifies that loss during a
large in-flight frame completes that frame before sending terminal state and
FIN, without truncating the stream.

A separate focus-order bug was fixed: remote APP activation received while a
preview button is held is applied only after forwarding its release. This avoids
dismissing the popup and cancelling its own click. `hover-focus-fix-result.json`
under the evidence directory records `passed=true`, `closed=true`, and
`left_released=true`; its VM run is `acceptance-c744fd19178e4799b2c8ed1499ebc790`.
Real VM mouse/window tests with simulated APP focus cover activation while held,
outside release, 20 rapid clicks, taskbar controls, and neutral-window focus.
They verify local ordering, not recovery of real remote Shell clicks. That stage's
22 library tests, one tab-fixture test, and strict all-target Clippy pass.

Actual 192 DPI testing exposed transitional UIA bounds: the taskbar had its new
screen origin while the button still reported old XAML-local coordinates. This
could hover Search and mistake its tooltip for the preview. The source now checks
the element and raw-view ancestry actually hit at the button center before moving
the pointer; UIA property events resume an open request when bounds settle, without
a polling timer. Generic `Xaml_WindowedPopupClass` candidates were removed. The
local anchor also checks hit identity for new geometry and keeps an unchanged,
validated shield visible.

New real-source evidence under deployment `bf38c37fd3c9436ba2db3eddc2e12dce`:

| Check | Result and evidence |
| --- | --- |
| Native 192 DPI preview | APP 1138×629, APP/Shell 192 DPI, and 1300×316 pixels captured directly from `XamlExplorerHostIslandWindow`; `native192-verified/frame.json` and the inspected `preview.png` |
| Tab selection | `native192-click/click.json` reports foreground tab HWND 590456; `fixture.jsonl` independently records PID 5152, sequence 157, `source_activate`, index 0 |
| Dedicated-session loss | `session-loss-verified/result.json` passes with both views cleared, `pointer_pressed=false`, and an explicit returned-to-console reason; `source.jsonl` also confirms `shutdown_complete` with `pressed=false` |

Subsequent source deployment `01a90248303b4bbfbf95bfa47ef1e46a` also passed an immediate
`Configure(192)` then `Open`, without a fixed settling delay: `immediate192-click/`
contains the 1300×316 native frame and click result. `source-before-host-test.jsonl`
rejects the stale Search hit (`valid=false`) before accepting the actual button
(`valid=true`); `fixture-before-host-test.jsonl` records selection at sequence 171,
index 1. Session-controller management changes are in research commit `2e8db24`.

In that deployment's first Host test, the user confirmed clear text but clicks
still failed. `client-1d8f3da280c14cc9b05378f0efaae4d0.log` shows hook flags 33/18,
without `OVER_POPUP`, while the UI thread hit the popup and received native
messages 513/514. Earlier VM edges were 97/82. The hook's hit check directly
blocked forwarding. It now reads an atomic geometry snapshot published by the UI
thread and tags each edge with the popup lifetime epoch. The UI thread validates
that epoch, HWND, alpha, and foreground. Hide, movement, and source-generation
changes invalidate old edges and explicitly cancel held input; DOWN/UP still
come from one ordered observer. An external foreground switch also supersedes
deferred activation with a new blur intent. The source queue's separate `Blur`
bug, which discarded an earlier release, is fixed and covered by ordering tests.

`hover-epoch-result.json`, guest run `acceptance-8da9fa88f2314e41870fd6d9f30ef897`,
passes the real-mouse `-FocusOnClick` suite, including 20 rapid clicks and outside
release, with `closed=true` and `left_released=true`. That stage passed 29 library
tests, two main tests, and the fixture test. The second Host test then recorded
97/82 edges, submitted DOWN/UP, real source `pointer_button` events, and fixture
selection at sequences 195/199 (indices 0/2). Input had arrived, but the fixture
only called `ShowWindow` instead of activating its parent. It now requests parent
foreground and records the actual outcome.

The following DPI run exposed the `windows 0.62.2` UIA callback ownership bug:
its generated COM thunk drops a borrowed `[in] VARIANT`, freeing the caller's
SAFEARRAY. The WER report is retained at
`738ee9f94ebf400bbb1ddda7a82020fc/crash.wer`. The lab uses an ABI-compatible raw
COM callback that immediately treats the argument as borrowed, with tests for
SAFEARRAY ownership and COM lifetime. See [windows-rs #3818](https://github.com/microsoft/windows-rs/issues/3818)
and [the upstream fix #3886](https://github.com/microsoft/windows-rs/pull/3886).
`wer-cleanup.json` confirms removal of the temporary diagnostic registry key and
`dump_count=0`.

Final deployment `b09c2761954d407aa29d98e61db2a619` binds fixture PID 9280 and parent
HWND 5439678. `dpi-parent-click-results.json` passes immediate configure/open at
192→144→192 DPI, capturing 1300×316, 975×239, and 1300×316 native previews. Each
click ends with parent HWND 5439678 in the foreground. `fixture-verified.jsonl`
records tab activation at sequences 17/26/35 and actual successful parent
activation at 19/28/37; `source-verified.jsonl` retains the full source trace.
The latest checks pass 31 library tests, two main tests, one hover-fixture test,
the four taskbar-tabs tests, and strict Clippy for all targets.

The user confirmed the third Host test opens normally and can be operated.
`client-60e14b8bbfc1498b891fa3c0a9d634fa.log` also records actual edges, command
submission, and remote activation. This completes the current clarity, popup,
and interaction acceptance; the detailed checklist below remains for regressions.

## Start the standalone diagnostic experiment

From the repository root, with the existing App Sandbox `ANYREMOTE-LAB` VM and its
management channel running, plus the previously deployed lab provider/remote IDD
and the research text-fixture binary. For a fresh private-display session:

```powershell
cargo build --release --manifest-path experiments/taskbar-tabs/Cargo.toml --target-dir experiments/taskbar-tabs/target --bins
./experiments/shell-preview/Session.ps1 -Start
./experiments/shell-preview/Session.ps1 -Status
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

These steps remain the repeatable regression checklist. The user confirmed the
current Host popup and interaction, while the native DPI/focus, APP pointer, and
local focus UI tests provide the separate evidence described above. Do not infer
that the brief user confirmation individually covers every checklist variation.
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
does not establish the new APP/DPI/focus tests. Host acceptance was pending at that stage; the final result is recorded above.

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
input before examining the independent fixture log. Its `--observe-ms`,
`--hold-ms` and `--hold-until-stopped` modes are diagnostic controls, not runtime
frame timers. `--hold-ms` waits for the source's button-down acknowledgement
before starting its observation; it does not claim Explorer has consumed the
input. `--expected-size W H` rejects a diagnostic click if the current image
extent differs from the measured preview.

The source now holds a reversible `WS_EX_NOACTIVATE` lease on its verified
Explorer panel until that native window hides. This removes the measured
button-down APP deactivation without replacing native mouse input or filtering
APP frames. HWND identity and an owned property cookie protect restoration from
handle reuse; cleanup preserves other style bits and gates reconnection until
the lease is released. The dedicated-VM check is intentional. This is still an
experiment, including its cleanup behavior if the source is forcibly killed.
See [the activation evidence](../../docs/taskbar-preview-video.md) for the
remaining proxy activation messages and actual paint results.

With a current `Start-IntegratedDemo.ps1 -NoClient` run and the original three-tab
fixture at 192 DPI, run `./experiments/shell-preview/Test-PreviewActivation.ps1`.
It checks real selection, actual APP paint state, release outside the panel,
held disconnect and native style cleanup. It refuses unverified panel sizes
before submitting clicks. Results and raw logs are saved under
`artifacts/preview-activation-20261012/replay-<id>/`; use `-AnalyzeOnly -Out <path>`
to recompute a saved report without operating the VM.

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
