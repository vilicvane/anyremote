# Android remote lab

Independent Android experiments; no dependency on `research/` or the product crates.
Results: [measured behavior](../../docs/android-remote-prestudy.md) and [capability options](../../docs/android-capability-options.md).

The second measured round implements an ordinary Remote APK: see
[ordinary APK results](../../docs/android-remote-ordinary-prestudy.md) and
[its build / UI / protocol guide](remote-app/README.md).

The separate [VirtualDevice lab](virtual-device-lab/README.md) measures system-permission
display, input, and audio APIs. See [its measured results](../../docs/android-virtual-device-prestudy.md)
for the temporary privileged environment, positive controls, and restored baseline.

## Local environment

Run commands from the repository root in PowerShell. This lab intentionally accepts
only `emulator-5580`, whose AVD name must be `AnyRemote_Android16_AOSP`. A real phone
may also be attached; never omit `-s emulator-5580` from an ADB command.

The existing AOSP Android 16 / API 36 x86_64 userdebug AVD and all generated data are
under ignored `artifacts/android-remote-20261013/`. The guest uses WHPX, two CPUs,
3 GiB RAM, SwiftShader, and no host camera/audio. This is a functional test environment,
not a hardware performance baseline. Local lifecycle commands are:

```powershell
./artifacts/android-remote-20261013/Start-AndroidResearch.ps1
./artifacts/android-remote-20261013/Stop-AndroidResearch.ps1
```

Those local scripts and the image are not distributed with this Git checkout.
`validation-result.json`, `image-source.json`, and the image's source manifest in
that artifact directory record the installed environment. Do not reuse an unrelated
AVD or overwrite another emulator's data to satisfy the hard-coded identity check.

Prerequisites: Node 24; Android SDK platform 36 and build-tools 36.0.0;
Android Studio JBR; WSL Ubuntu with `ffmpeg` for image evidence. The client expects
the official [scrcpy 5.0.1 Windows release](https://github.com/Genymobile/scrcpy/releases/tag/v5.0.1)
extracted at `artifacts/android-remote-20261013/tools/scrcpy-win64-v5.0.1/`.
The `scrcpy-server` SHA256 is
`764eb6f79811d5211fe9df341120882ba9994c7a61b897d7bf3fb662e53bc536`.
Its protocol is version-specific; it is not AnyRemote's proposed transport.

## Build and operate

Build and install the two ordinary-permission [fixtures](fixture/README.md):

```powershell
./experiments/android-remote/fixture/Build-Fixture.ps1
$adb = "$env:LOCALAPPDATA/Android/Sdk/platform-tools/adb.exe"
& $adb -s emulator-5580 install -r artifacts/android-remote-20261013/fixture-build/anyremote-alpha.apk
& $adb -s emulator-5580 install -r artifacts/android-remote-20261013/fixture-build/anyremote-beta.apk
node experiments/android-remote/scrcpy-lab.mjs
```

Keep that terminal running. In another terminal, send commands to the temporary
loopback endpoint. It controls only this AVD, does not authenticate callers, and
must be stopped with `finish` when testing is over. Do not expose it to a network.

```powershell
function Lab($command) {
    Invoke-RestMethod http://127.0.0.1:28190/command -Method Post -Body ($command | ConvertTo-Json -Compress)
}
Lab @{op='start';name='main';main=$true}
Lab @{op='start';name='alpha';display='900x700/160'}
Lab @{op='start';name='beta';display='800x600/160'}
Lab @{op='app';name='alpha';package='dev.anyremote.research.alpha'}
Lab @{op='app';name='beta';package='dev.anyremote.research.beta'}
Lab @{op='tap';name='alpha';x=400;y=174}
Lab @{op='tap';name='beta';x=400;y=174}
Lab @{op='resize';name='alpha';width=700;height=900}
Lab @{op='status'}
./experiments/android-remote/Save-Evidence.ps1 -Label example -Frames
Lab @{op='finish'}
```

Commands are asynchronous with respect to Android. Wait for fixture events and
current video dimensions before asserting a result. Coordinates above assume the
fixture layout at the stated sizes; inspect the frame after a configuration change.
`Save-Evidence` records cumulative app events and system dumps, then resets each
encoder (not its display) and waits for a new session's written config/keyframe.
It decodes that session's first frame. A capture is not an atomic cross-service
snapshot. Evidence labels cannot be reused.

Other controls: `text` with `text`; `press` with Android `keycode`; `key` with
`action` 0/1 and optional `meta`; `touch` with `action` 0/1/2, `x`, `y`, and optional
`pointer`; `stop` with `name`. A stream started with `destroy=true` destroys its
tasks when the display closes; the default migrates content back to the main display.
Do not assume either policy preserves an Activity instance. `finish` closes all
owned streams, verifies server exit, removes their forwards and the pushed server.
Interrupted runs retain their artifacts; inspect the exact SCID in `events.jsonl`
before cleaning any orphan server. Do not kill all ADB or app_process processes.

For direct visual interaction with the same fixtures, use the official client:

```powershell
$env:ADB = "$env:LOCALAPPDATA/Android/Sdk/platform-tools/adb.exe"
& ./artifacts/android-remote-20261013/tools/scrcpy-win64-v5.0.1/scrcpy.exe --serial=emulator-5580 --new-display=900x700/160 --start-app=dev.anyremote.research.alpha --no-vd-destroy-content --no-audio
```

This creates another display. Finish the protocol experiment first when comparing
task migration so that concurrent clients do not change the experiment's initial state.

## Evidence discipline

- Touch/key/text acceptance comes from the fixture event log, not successful socket writes.
- Count task ID, process ID, Activity UUID, restored state, and display ID separately.
- `FLAG_SECURE` on this non-secure virtual display blacks out the window and drops input.
  A failed attempt to tap its switch off is not a successful off state. In this lab,
  the task was moved back to display 0, the fixture's own switch disabled, then moved back.
- A PIN was temporarily set only inside this disposable AVD to prove true keyguard
  lock. It was cleared and the original disabled-lockscreen state restored afterward.
- The first exploratory run used cumulative frame counts for snapshot readiness;
  retained H.264 was decoded and the reported frames inspected. The final script
  adds per-session written-keyframe readiness and refuses ADB/decode failures.
- APP audio, full IME composition, MediaProjection, Accessibility, OEM devices,
  reboot recovery, and real-user physical input are outside this first measured round.

## Ordinary APK acceptance entry

Build the fixtures and `./experiments/android-remote/remote-app/Build-Remote.ps1`,
then install the three APKs explicitly on `emulator-5580`. Start the lab host:

```powershell
node experiments/android-remote/host-lab.mjs
```

Open **AnyRemote ordinary research** in the AVD, connect to the default
`10.0.2.2:28200`, and grant projection through the actual Android consent dialog.
Enable its accessibility service in Settings for node / gesture tests; enable and
select its experimental input method for composition tests. The IME has no keyboard
or candidate UI. Restore the previous input method and accessibility settings when
finished. Use only the synthetic Alpha / Beta fixtures.

In a separate PowerShell terminal:

```powershell
function Remote($command) {
    Invoke-RestMethod http://127.0.0.1:28201/command -Method Post `
        -ContentType 'application/json; charset=utf-8' `
        -Body ($command | ConvertTo-Json -Compress)
}
Remote @{op='status'}
Remote @{op='launch-fixture'}
# Wait for the Alpha window, then inspect its nodes and captured frame.
Remote @{op='a11y-dump'}
Remote @{op='a11y-click';description='increment-counter'}
Remote @{op='capture'}
Remote @{op='projection-stop'}
Remote @{op='host-finish'}
```

The host writes every command, event, PNG and PCM under a fresh
`artifacts/android-remote-20261013/ordinary-runs/` directory. This TCP path uses no
ADB forwarding. The loopback HTTP endpoint is unauthenticated and only intended
for this local lab. Commands complete before all Android callbacks or pixels have
necessarily updated; check fixture logs, `timestampNs`, IME binding and gesture
completion. Frames are requested PNG snapshots, not a video performance benchmark.
The APK retries a lost host connection; use its Disconnect button or stop the APP
when ending the experiment.

For the audio fixture, independently configure both tone sources and record the
requested UIDs / policies. Run `node experiments/android-remote/Analyze-Audio.mjs
<capture.pcm> --reference <mixed.pcm>` to check actual samples, frequency content
and transport completeness. `--self-test` checks the analysis with synthetic signals.
