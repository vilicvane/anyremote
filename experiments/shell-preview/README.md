# Shell preview pixels over QUIC

An unpublished Windows experiment for presenting the remote taskbar preview panel
as pixels and returning pointer input to the remote Shell. The application remains
responsible for its original tabs and windows. The native three-tab panel has been
captured over QUIC; selecting the green tab and closing the blue tab reached the
source application. The current client opens minimized as **AnyRemote - Taskbar
Video Preview**. Hovering its taskbar icon is now the preview entry point. This
new local hover integration passed its VM UI acceptance using a recorded panel
image. Real Host user acceptance is still pending; the earlier real-source images
came from a separate, larger client window. See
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
foreground-window change also requests cancellation. The main window contains
a read-only image, status, and usage hint; pointer input there is not forwarded.
The old **Open preview** button has been removed. This
adapter currently supports the primary display's bottom taskbar. Secondary,
vertical, or automatically hidden taskbars are outside the tested scope.

## Start the experiment

From the repository root, with the existing App Sandbox `ANYREMOTE-LAB` VM and its
management channel running:

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Build
```

The default target is the taskbar button whose UIA AutomationId is
`Appid: AnyRemote.Lab.Tabs.Source`. Its source fixture must already be running in
ordinary user session 1. The launcher does not start, close, or rearrange other
fixtures. Use `-AppId 'Appid: <identity>'` to select another published taskbar
button, `-GuestAddress` / `-Port` for its direct network endpoint, or `-SessionId`
to select the existing interactive session.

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
private key, and 32-byte random token encoded as hexadecimal text. Only the
executable, certificate, key, and token are copied into that guest run directory.
The certificate is pinned by the client; no certificate is installed into a trust
store. Treat the token and private key as credentials and keep the ignored artifact
directories out of commits.

The launcher uses the management channel to prepare the directory and a VM firewall
rule, then starts the source once with the ordinary lab user's token. Subsequent
viewing and pointer input use direct QUIC. The firewall rule is limited to that
source executable, UDP port, and the Host address chosen by `Find-NetRoute`.
No Host firewall configuration is changed. The lab management scripts are runtime
deployment helpers, not application transport dependencies.

## Reopen and clean up

Closing the client leaves the source running. Reopen using its recorded certificate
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
```

`-Stop` closes that recorded Host client and signals the guest source's unique
named stop event. The source cancels its gesture on its input thread, releases
capture resources, records `shutdown_complete` with `pressed=false`, and exits.
For a live recorded source, the launcher waits up to ten seconds and checks this
acknowledgment before deleting its uniquely named VM firewall rule and both
machines' run key/token. It does not force-kill a guest source that fails to
confirm shutdown; it stops cleanup and retains the run for inspection or retry.

Logs, public certificate, executable, and records are kept for inspection. The
launcher never recursively removes directories or stops other lab applications.
After successful `-Stop`, create a new run instead of reopening revoked
credentials. If deployment fails, use the saved record to inspect and clean up
partial work. An unknown management outcome is not evidence that the operation
did not execute.

## Acceptance and boundaries

Hover the taskbar icon for **AnyRemote - Taskbar Video Preview**, then move into
the popup and select an item. The remote Shell handles its hover effect, tab
selection, and close button. Move outside the popup/button region to dismiss it;
external clicks and foreground changes also close it. The source application must expose a real taskbar group;
the launcher does not create the fixture. Closing a tab changes that source
application's state, so the original three-tab example may later show fewer tabs.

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
the client's button with transparent corners. Eight unit tests and strict Clippy
for all targets also pass. Host user acceptance remains pending.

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
