# Android remote research fixture

Two deliberately simple ordinary-permission APKs share one Java implementation. They are experiment instruments, not a product client. They request no Android permissions. `MainActivity` and `SecondActivity` use the default non-embedded policy; only `EmbeddedActivity` declares `allowEmbedded=true`.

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

The probe uses a separate task affinity and `singleTask`, so subsequent command intents reach the instance that owns the display. `launchRequested` means the asynchronous launch call returned; confirm the target's own event log and `dumpsys` before treating it as successful or asserting its destination display. Exceptions record the actual framework message. The probe drains and immediately closes captured frames without saving them. Displays and ImageReader surfaces are released by the release action and by `onDestroy`; process death also tears down the app-owned display. Releasing a display can migrate or destroy tasks according to framework policy, which should be recorded separately.
