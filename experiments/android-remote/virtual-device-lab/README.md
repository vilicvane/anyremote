# VirtualDevice SystemApi experiment

This isolated Android 16 lab measures the actual VirtualDevice display, input, playback capture, and microphone-injection APIs. Its package is `dev.anyremote.research.virtualdevice`. It is deliberately separate from the ordinary-permission controller and target fixtures.

Measured results, permission provisioning and cleanup evidence are in [the VirtualDevice report](../../../docs/android-virtual-device-prestudy.md).

**A successful run under shell/root provisioned roles or relaxed hidden-API policy proves only that this VM's implementation can perform the operation. It does not prove that an ordinary sideloaded app can acquire those permissions, or that OEM/priv-app deployment has been implemented.** The ordinary fixture's negative Companion probe remains the control case. The APK itself never changes roles, associations, device-owner state, system files, or hidden-API settings.

## Build and preconditions

Run `./Build-Lab.ps1`. It compiles Java against SDK 36 and uses the existing build-tools 36.0.0. The output APK, signing key, build intermediates, and SHA-256 manifest go under ignored `artifacts/android-remote-20261013/virtual-device-build/`. The key is reused across builds. No Gradle or AOSP build is required because hidden APIs are invoked reflectively with the exact Android 16 SDK-source signatures.

The operator must first record the VM's existing state and supply a CDM association ID belonging to this package/user with an accepted streaming profile. Creation requires `CREATE_VIRTUAL_DEVICE`; trusted displays additionally require `ADD_TRUSTED_DISPLAY`, and `lockState=1` requires `ADD_ALWAYS_UNLOCKED_DISPLAY`. Audio capture/injection uses `MODIFY_AUDIO_ROUTING` and recording permissions; declaring a permission is not a grant. `status` logs the actual permission levels/grants, role ownership, UID, install flags, and source path before any capability conclusion is drawn. If the operator temporarily changes role qualification or hidden-API policy in the research VM, those changes and their restoration must be recorded alongside the result.

## Commands

All commands target the single existing `ProbeActivity`. Activity recreation releases resources and does not replay commands. Log records append to `files/events.jsonl` and logcat tag `AnyRemoteVirtualDevice`. API exceptions include their full cause and stack. `commandReturned` and input `*CallReturned` events are not delivery acknowledgements; inspect target fixture events and system state.

```powershell
$adb = "$env:LOCALAPPDATA/Android/Sdk/platform-tools/adb.exe"
$component = 'dev.anyremote.research.virtualdevice/.ProbeActivity'
& $adb -s emulator-5580 install -r artifacts/android-remote-20261013/virtual-device-build/anyremote-virtualdevice.apk
& $adb -s emulator-5580 shell am start -n $component --es command status
# Use the association ID actually created for this lab package; 123 is an example.
& $adb -s emulator-5580 shell am start -n $component --es command create --ei association 123
& $adb -s emulator-5580 shell am start -n $component --es command inputs
& $adb -s emulator-5580 shell am start -n $component --es command launch --es slot alpha
& $adb -s emulator-5580 shell am start -n $component --es command launch --es slot beta
& $adb -s emulator-5580 shell am start -n $component --es command snapshot --es label initial
& $adb -s emulator-5580 shell run-as dev.anyremote.research.virtualdevice cat files/events.jsonl
```

`create` defaults to two displays (`alpha`, `beta`), each 800×600 at 160 dpi. Optional integer extras are `width`, `height`, `flags`, `lockState`. Default display flags 17419 are `PUBLIC | PRESENTATION | OWN_CONTENT_ONLY | TRUSTED | OWN_FOCUS`; requested and actual flags are logged. Default `lockState=0` follows device lock behavior; `1` requests the separately permissioned always-unlocked mode. Device parameters explicitly select `POLICY_TYPE_AUDIO=1 / DEVICE_POLICY_CUSTOM=1`; the current synthetic test user is included in `usersWithMatchingAccounts`. This is lab configuration, not proof of real cross-device account authentication.

`inputs` creates a touchscreen and `en-US/qwerty` keyboard per display; `slot` optionally limits it to one. `launch` defaults to the corresponding fixture's `MainActivity` using `VirtualDevice.launchPendingIntent`; `mode=options` compares direct `ActivityOptions.setLaunchDisplayId`. Optional `package`/`activity` replace the target; `targetCommand`, `policy`, `usage`, `label`, and `seconds` pass through to the target Intent.

```powershell
# Coordinates are pixels in the selected virtual display. Use fixture/UI evidence to pick targets.
& $adb -s emulator-5580 shell am start -n $component --es command tap --es slot alpha --ef x 150 --ef y 220
& $adb -s emulator-5580 shell am start -n $component --es command press --es slot alpha --ei keycode 29
# Individual transitions support held-key/pointer tests; explicitly release held keys.
& $adb -s emulator-5580 shell am start -n $component --es command key --es slot beta --ei keycode 30 --ei action 0
& $adb -s emulator-5580 shell am start -n $component --es command key --es slot beta --ei keycode 30 --ei action 1
# Cancel a held pointer when aborting the gesture; UP would complete it and can trigger a click.
& $adb -s emulator-5580 shell am start -n $component --es command touch --es slot alpha --ei action 0 --ef x 150 --ef y 220
& $adb -s emulator-5580 shell am start -n $component --es command touch --es slot alpha --ei action 3 --ef x 150 --ef y 220
```

`touch` accepts action 0/1/2/3 (DOWN/UP/MOVE/CANCEL), `x`, `y`, and always uses pointer ID 0. DOWN/UP/MOVE use `TOOL_TYPE_FINGER=1`; CANCEL uses `TOOL_TYPE_PALM=5`, as required by SDK 36 `VirtualTouchEvent.Builder`. Its uinput path expresses cancellation through a palm-type transition; CANCEL with FINGER is rejected before injection. `touchCallReturned` logs both action and tool type, but target fixture `ACTION_CANCEL` and absence of a click must be checked independently. `tap` sends down/up. `key` accepts action 0/1 and Android `keycode`; `press` sends down/up. Each virtual input device is associated with exactly one display. `snapshot` writes the most recently received frame for both displays as `<label>-alpha.png` and `<label>-beta.png`; it logs frame counts and frame timestamps. A PNG can be stale if the stream stopped, so retain those fields. Labels cannot overwrite existing snapshots. ImageReaders drain continuously; only one latest bitmap is retained per display, and this functionality probe is not intended for latency or throughput benchmarking.

## Virtual audio and microphone

`LabAudio` uses the exact `createVirtualAudioDevice(VirtualDisplay, Executor, AudioConfigurationChangeCallback)`, `startAudioCapture(AudioFormat)`, and `startAudioInjection(AudioFormat)` APIs. Each job lasts 1–20 seconds and writes 48 kHz mono PCM16LE. Capture selection is controlled by the framework's apps-on-display routing, not an arbitrary requested UID. Playback/recording configuration callback details are logged. A source file for injection proves what the API accepted; microphone acceptance requires the destination fixture's recorded PCM to contain the injected frequency.

```powershell
# Use a freshly created device/display with no target Activity on alpha yet.
& $adb -s emulator-5580 shell am start -n $component --es command audio-capture --es slot alpha --es label alpha-media --ei seconds 16
# Wait for virtualAudioStarted, then add the 440 Hz source UID to the display.
& $adb -s emulator-5580 shell am start -n $component --es command launch --es slot alpha --es activity dev.anyremote.research.fixture.AudioActivity --es targetCommand tone-on --es policy all --es usage media
# Wait for virtualAudioCompleted. Repeat beta only after its audio route is initialized;
# launch beta's 880 Hz source after virtualAudioStarted, while beta's display was empty.

# On a fresh empty alpha display, initialize injection first.
& $adb -s emulator-5580 shell am start -n $component --es command audio-inject --es slot alpha --es label injected660 --ei seconds 16 --ei frequency 660
# Wait for virtualAudioStarted. With fixture RECORD_AUDIO granted for this VirtualDevice, then add its recorder.
& $adb -s emulator-5580 shell am start -n $component --es command launch --es slot alpha --es activity dev.anyremote.research.fixture.MicActivity --es targetCommand mic-start --es label injected660 --ei seconds 8
```

For the microphone permission, first launch MicActivity with `targetCommand=request-permission` inside the VirtualDevice and complete its actual permission dialog. Its `micPermissionResult` must report the correct device ID and `recordPermission=0`. A physical-device `pm grant` does not cover custom virtual audio. Then establish the audio route and explicitly start the receiver; permission approval itself never starts recording.

Do not apply MediaProjection's source capture-policy rules to this route. The measured Android 16 VirtualAudioDevice mix is `LOOP_BACK` only and captured the fixture under ALL, SYSTEM and NONE source policies. The `allowPrivilegedPlaybackCapture` switch and ordinary playback opt-out checks apply to `LOOP_BACK | RENDER`; see the report for exact source conditions and limits.

Initialize virtual audio **before** the target UID enters the display. The Android 16 route listener observes display UID-membership changes; starting capture after an unchanged set of target apps is already running can miss the routing update and produce empty/silent evidence. For repeatable independent jobs, close/recreate the lab device and start with an empty target display, or explicitly verify that the target UID leaves and subsequently re-enters after audio startup. A receiver that was already present is not a valid initial-route test. Retain audio configuration callbacks and Activity display events to establish this ordering.

Audio files are `files/virtual-audio-capture-<label>.pcm` and `files/virtual-audio-inject-<label>.pcm`; the receiver writes `files/mic-<label>.pcm` inside its fixture package. One audio job is active at a time. Completion closes its VirtualAudioDevice; `audio-stop` requests early cancellation. Audio `close()` waits at most 1.5 seconds for the worker and refuses to tear down the parent device if cleanup is still pending.

```powershell
& $adb -s emulator-5580 shell am start -n $component --es command audio-stop
& $adb -s emulator-5580 shell am start -n $component --es command close
```

Close tears down audio, keyboards/touchscreens, displays/ImageReaders/bitmaps, and the VirtualDevice. It does not explicitly cancel held touches or release keys before removing input devices. Teardown must not be interpreted as gesture cancellation: the VM follow-up observed a held pointer becoming UP and triggering a fixture click. To test abort semantics, send touch CANCEL and held-key UP explicitly, verify target events, then close. Verify `virtualDeviceClosed` and absence of the device/display/input IDs in `dumpsys`; then independently restore any external role/association/hidden-API changes and verify after a normal guest reboot. Private evidence remains until the operator deliberately removes the lab app or its data. The ordinary install supports `run-as`; the measured priv-app label rejected it, so extraction used root only for this lab package's own files.

## Signature sources

Reflection signatures are taken from installed SDK 36 source files and the Android 16 source baseline:

- [VirtualDeviceManager](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/companion/virtual/VirtualDeviceManager.java): creation, display, PendingIntent, input, audio, close.
- [VirtualDeviceParams](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/companion/virtual/VirtualDeviceParams.java): name, lock state, matching users and audio policy.
- [VirtualTouchscreenConfig](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/hardware/input/VirtualTouchscreenConfig.java) and [VirtualKeyboardConfig](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/hardware/input/VirtualKeyboardConfig.java): builders and display association.
- [VirtualTouchEvent](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/hardware/input/VirtualTouchEvent.java): CANCEL/PALM pairing, with `TOOL_TYPE_PALM=5` defined by SDK 36 `MotionEvent`.
- [VirtualAudioDevice](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/companion/virtual/audio/VirtualAudioDevice.java): capture/injection lifecycle and callbacks.
