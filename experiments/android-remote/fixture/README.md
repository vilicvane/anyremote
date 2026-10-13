# Android remote research fixture

Two deliberately simple ordinary-UID APKs share one Java implementation. They are experiment instruments, not a product client. They declare `REQUEST_COMPANION_PROFILE_APP_STREAMING` and `CREATE_VIRTUAL_DEVICE` solely for a negative permission probe: ordinary sideloading is expected to leave both denied, and the probe records their actual grant state. `RECORD_AUDIO` is also declared for the explicitly started microphone fixture and must be granted before that test. No shell or privileged identity is borrowed. `MainActivity` and `SecondActivity` use the default non-embedded policy; only `EmbeddedActivity` declares `allowEmbedded=true`.

## Build

Run `./Build-Fixture.ps1` from PowerShell. It uses Android SDK 36 / build-tools 36.0.0 and Android Studio's JBR, with configurable SDK/JDK/output paths. Java is compiled directly through `javac`, `d8`, `aapt2`, `zipalign`, and `apksigner`; Gradle and Maven are unnecessary. All outputs, including the local research signing key, stay under ignored `artifacts/android-remote-20261013/fixture-build/`. Builds reuse that key so `adb install -r` preserves installed app data. The generated `build-result.json` includes SHA-256 values. Fresh work directories retain each build's intermediate evidence.

Outputs are `anyremote-alpha.apk` and `anyremote-beta.apk`. Package IDs are `dev.anyremote.research.alpha` and `dev.anyremote.research.beta`; component class names always start with `dev.anyremote.research.fixture`.

## Run and collect evidence

Example commands, explicitly scoped to the research emulator:

```powershell
$adb = "$env:LOCALAPPDATA/Android/Sdk/platform-tools/adb.exe"
& $adb -s emulator-5580 install -r artifacts/android-remote-20261013/fixture-build/anyremote-alpha.apk
& $adb -s emulator-5580 install -r artifacts/android-remote-20261013/fixture-build/anyremote-beta.apk
& $adb -s emulator-5580 shell am start -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.MainActivity
& $adb -s emulator-5580 shell run-as dev.anyremote.research.alpha cat files/events.jsonl
```

Each app has a colored background, counter, native text editor, `FLAG_SECURE` switch, second Activity, cross-app launch, system document picker, and ordinary-permission probe. PID, task ID, display ID, instance UUID, and dimensions are shown in the UI. Counter, editor text, and secure flag are saved through Activity instance state. No `configChanges` exemption is declared: resizing can reconstruct the Activity, and logs distinguish that from task/process continuation. The editor also participates in Android's native view-state restoration.

`files/events.jsonl` records elapsed realtime, wall time, process, task, display, Activity instance, lifecycle, focus, input events, and editor changes. The same events go to the `AnyRemoteFixture` logcat tag. Text includes full editor content and must only be synthetic research text. Logs append until the operator deliberately removes them. Touch logs include all dispatched motions, so this instrument is for functionality/state checks, not unbiased latency measurements.

## Ordinary UID display probe

The probe is exported so ADB can request an experiment, but **every tested API call runs in the APK's ordinary UID**. No shell permission is inherited. `TRUSTED` (`1 << 10`) and `OWN_FOCUS` (`1 << 14`) values are taken from API 36 SDK source `android/hardware/display/DisplayManager.java`; specifying those integer bits does not bypass framework permission checks.

Verify the test identities explicitly when collecting permission evidence:

```powershell
& $adb -s emulator-5580 shell id
& $adb -s emulator-5580 shell run-as dev.anyremote.research.alpha id
& $adb -s emulator-5580 shell run-as dev.anyremote.research.beta id
```

With non-root adbd, the first command should report `uid=2000(shell)`; the latter two should report distinct application UIDs. Both APKs use the same research signing key, but they do not declare a shared UID or request signature permissions. `run-as` exists because these fixtures are debuggable and is used only to inspect their private evidence files. A `run-as` subprocess can have a different SELinux domain from an Activity process, so do not replace the in-APK probe with a `run-as` shell command when testing API permissions. Record the display's owner UID from `dumpsys display` alongside the probe events to establish which process identity created it. A successful display-creation return is not proof that every requested flag took effect: compare requested flags with the reported actual flags and test the corresponding behavior.

```powershell
# Test private/public own-content displays, trusted and own-focus flag combinations.
& $adb -s emulator-5580 shell am start -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.ProbeActivity --es command matrix

# Keep a public, own-content display alive, then request a third-party launch.
& $adb -s emulator-5580 shell am start -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.ProbeActivity --es command create --ei flags 9
& $adb -s emulator-5580 shell am start --activity-single-top -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.ProbeActivity --es command launch --es package dev.anyremote.research.beta --es activity dev.anyremote.research.fixture.MainActivity

# Compare allowEmbedded=true, then explicitly release the display.
& $adb -s emulator-5580 shell am start --activity-single-top -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.ProbeActivity --es command launch --es package dev.anyremote.research.beta --es activity dev.anyremote.research.fixture.EmbeddedActivity
& $adb -s emulator-5580 shell am start --activity-single-top -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.ProbeActivity --es command release
```

The probe uses a separate task affinity and `singleTask`, so subsequent command intents reach the instance that owns the display. `launchRequested` means the asynchronous launch call returned; confirm the target's own event log and `dumpsys` before treating it as successful or asserting its destination display. Exceptions record the actual framework message. The probe drains and immediately closes captured frames without saving them. Displays and ImageReader surfaces are released by the release action and by `onDestroy`; process death also tears down the app-owned display. Releasing a display can migrate or destroy tasks according to framework policy, which should be recorded separately. Activity recreation releases its display and does not replay the last command; it logs `probeRecreated` instead.

### Presentation bootstrap

The `presentation` command shows an ordinary application `Presentation` on the existing display. Create this display with flags **11** (`PUBLIC | PRESENTATION | OWN_CONTENT_ONLY`): in the Android 16 research VM, flags 9 omitted `PRESENTATION` and `Presentation.show()` failed with `InvalidDisplayException`, while flags 11 produced attachment/first draw. It logs `presentationShown`, `presentationAttached`, and `presentationFirstDraw` with the destination display ID. Wait for attachment/first draw and check `dumpsys window` before testing whether having an existing window changes activity-launch eligibility. Every event now includes the process's `uid` and `binderCallingUid`; callbacks normally report the same ordinary UID for both. This does not inherit the shell identity of `am start`.

```powershell
$probe = 'dev.anyremote.research.alpha/dev.anyremote.research.fixture.ProbeActivity'
& $adb -s emulator-5580 shell am start -n $probe --es command create --ei flags 11
& $adb -s emulator-5580 shell am start -n $probe --es command presentation
# Run each comparison separately and inspect events/dumpsys after each call.
& $adb -s emulator-5580 shell am start -n $probe --es command launch --es package dev.anyremote.research.alpha --es activity dev.anyremote.research.fixture.EmbeddedActivity
& $adb -s emulator-5580 shell am start -n $probe --es command launch --es package dev.anyremote.research.alpha --es activity dev.anyremote.research.fixture.MainActivity
& $adb -s emulator-5580 shell am start -n $probe --es command launch --es package dev.anyremote.research.beta --es activity dev.anyremote.research.fixture.EmbeddedActivity
& $adb -s emulator-5580 shell am start -n $probe --es command launch --es package dev.anyremote.research.beta --es activity dev.anyremote.research.fixture.MainActivity
& $adb -s emulator-5580 shell am start -n $probe --es command dismiss-presentation
& $adb -s emulator-5580 shell am start -n $probe --es command release
```

Presentation dismissal happens before releasing its virtual display. A successful launch may leave an app window on the display after the Presentation is dismissed, so a fresh display is needed for a clean no-presence baseline.

## Synthesized audio sources

`AudioActivity` uses a separate `singleTask` task and emits alpha = 440 Hz / beta = 880 Hz. The source is a one-second looping static `AudioTrack`: 48,000 Hz, mono PCM16, peak sample value 8191. There is no sample writer thread or polling timer. It intentionally does not request audio focus or stop when paused, allowing simultaneous tones for per-UID capture/mixing tests. It stops on `tone-off` and `onDestroy`. This is a controlled short research source, not a background playback service: process death stops it; no foreground-service lifetime is claimed. Host audio need not be audible for another Android component to attempt playback capture.

Both APKs declare `allowAudioPlaybackCapture=true`. Track capture policy values use the actual Android constants: `all` = `ALLOW_CAPTURE_BY_ALL` (1), `system` = `ALLOW_CAPTURE_BY_SYSTEM` (2), `none` = `ALLOW_CAPTURE_BY_NONE` (3). There is no `ALLOW_CAPTURE_BY_APPS` constant. Usage values are `media` = `USAGE_MEDIA` (1) and `voice-communication` = `USAGE_VOICE_COMMUNICATION` (2). Policy/usage changes reconstruct a running track; the log records the gap and new audio session. The fixture does not modify the application-wide capture policy, and reports its current value separately.

```powershell
$alphaAudio = 'dev.anyremote.research.alpha/dev.anyremote.research.fixture.AudioActivity'
$betaAudio = 'dev.anyremote.research.beta/dev.anyremote.research.fixture.AudioActivity'
& $adb -s emulator-5580 shell am start -n $alphaAudio --es command tone-on --es policy all --es usage media
& $adb -s emulator-5580 shell am start -n $betaAudio --es command tone-on --es policy all --es usage media
& $adb -s emulator-5580 shell am start -n $alphaAudio --es command capture-policy --es policy none
& $adb -s emulator-5580 shell am start -n $alphaAudio --es command capture-policy --es policy system
& $adb -s emulator-5580 shell am start -n $alphaAudio --es command capture-policy --es policy all --es usage voice-communication
& $adb -s emulator-5580 shell am start -n $alphaAudio --es command status
& $adb -s emulator-5580 shell am start -n $alphaAudio --es command tone-off
& $adb -s emulator-5580 shell am start -n $betaAudio --es command tone-off
```

`toneStarted` records attributes, session ID, source format, and playback state; `audioStatus` includes playback-head progress and media/voice volume indices. Successful playback calls do not establish capture success: check the captured PCM frequency content and silence separately.

## Accessibility and IME contrasts

`CanvasActivity` contains an ordinary button (`native-counter`) and text editor (`native-editor`) above an orange custom view. The custom view draws its own text, intentionally sets `IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS`, and has no text editor/InputConnection. It logs `canvasBounds` in screen coordinates, `canvasTouch`, `canvasTap`, and physical `canvasKey` events. Thus node actions can be compared with coordinate gestures without mistaking absence of semantic text support for failed touch delivery. Native controls log `nativeClick`/`nativeText`.

```powershell
& $adb -s emulator-5580 shell am start -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.CanvasActivity
```

`MainActivity`'s native editor logs selection and composing-span state (`editorState`) as well as `setComposingText`, `setComposingRegion`, `commitText`, and `finishComposingText` InputConnection calls. `afterSetComposingText` and `afterCommitText` snapshots run after the operation, so TextWatcher timing does not falsely claim a live composing span. The command below queries the current editor state if MainActivity is already the top Activity of that task; confirm instance/task ID to avoid accidentally querying a new Activity.

```powershell
& $adb -s emulator-5580 shell am start --activity-single-top -n dev.anyremote.research.alpha/dev.anyremote.research.fixture.MainActivity --es command editor-state
```

Use only synthetic text. Text presence alone is not evidence that IME composition works; inspect composing start/end and the operation log.

## Companion app-streaming permission probe

`CompanionProbeActivity` uses public SDK APIs to inspect the installed package's UID, system/update flags, source path, companion-device feature, the two declared permissions' protection levels and grant results, and app-streaming role availability/ownership. `associate` requests the app-streaming device profile with `selfManaged=false`; it records synchronous exceptions and asynchronous failure callbacks independently. `companionAssociateReturned` only means the call returned, not that association succeeded. It never opens a pairing confirmation UI. If an unexpected auto-approved association is created, it records and immediately disassociates that new ID.

```powershell
$companion = 'dev.anyremote.research.alpha/dev.anyremote.research.fixture.CompanionProbeActivity'
& $adb -s emulator-5580 shell am start -n $companion --es command inspect
& $adb -s emulator-5580 shell am start -n $companion --es command associate
& $adb -s emulator-5580 shell run-as dev.anyremote.research.alpha cat files/events.jsonl
```

The ordinary-APK result is denied permissions and a rejected association request. The separate [VirtualDevice experiment](../../../docs/android-virtual-device-prestudy.md) records system-permission positive controls; this negative probe does not validate those paths or modify role grants, system partitions, device-owner state, or hidden-API policy.

## Synthetic microphone receiver

`MicActivity` is a separately exported single-task target for the privileged VirtualDevice experiment. Commands are `mic-start`, `mic-stop`, and `status`; `mic-start` accepts a unique `label`, `seconds` (1–20, default 8), and integer AudioSource `source` (default MIC=1). It requires a previously granted `RECORD_AUDIO` permission, records at most the requested duration, and writes `files/mic-<label>.pcm` as 48 kHz mono PCM16LE. `micStarted`/`micCompleted` include the Activity's device/display identity, recording configuration, frame count, RMS, peak, and error. The `AudioRecord` uses the Activity context so virtual-device routing can be tested. Use only the research VM's synthetic input. It stops on explicit cancellation or destruction, and does not claim a foreground-service/background recording entitlement.

`request-permission` requests RECORD_AUDIO in the Activity's current device context and logs the result without starting recording. With custom VirtualDevice audio, a default-device `pm grant` does not cover that virtual device; request permission within its display and verify `deviceId` and `recordPermission` before recording.
