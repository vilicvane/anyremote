# Shell preview pixels over QUIC

An unpublished Windows experiment for presenting the remote taskbar preview panel
as pixels and returning pointer input to the remote Shell. The application remains
responsible for its original tabs and windows. The native three-tab panel has been
captured over QUIC; selecting the green tab and closing the blue tab reached the
source application. See [the evidence report](../../docs/taskbar-preview-video.md)
for the exact scope, completed protocol lifecycle checks, and remaining Host UI
acceptance.

## Capture and transport

UI Automation locates the selected taskbar button. A persistent source process
opens its actual Shell preview and follows WinEvent and Windows Graphics Capture
notifications. The verified Windows 11 panel belongs to Explorer's
`XamlExplorerHostIslandWindow`: its HWND covers 1920×1080, while its nontransparent
preview occupies about 650×158 pixels. WGC captures that HWND, then the source
validates and crops the alpha bounds near the selected taskbar button. It preserves
the panel's pixels and alpha; the Host composites them against the local panel
background. It does not rebuild titles, tab images, or close buttons.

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

Use **Open preview**, then move over and select an item in the pixel panel. The
remote Shell handles its hover effect, tab selection, and close button. Escape
requests cancellation. The source application must expose a real taskbar group;
the launcher does not create the fixture. Closing a tab changes that source
application's state, so the original three-tab example may later show fewer tabs.

VM evidence covers the three-tab image, green/red selection, blue/green close,
rapid panel reopen with a new generation, stale-generation rejection, drag-out
release, disconnect while pressed, transparent-pixel rejection, and safe source
shutdown while a close button is held. The cancellation cases produced no extra
source activation or close. These were protocol probes against the real Shell;
the native Host client's `WM_ACTIVATE` focus-loss path still needs UI acceptance.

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
- This is a lab client, not the formal AnyRemote client or a complete native Host
  taskbar integration. The launcher does not change taskbar grouping preferences,
  pinned applications, or the original application's published tab model.
