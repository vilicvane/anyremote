# Ordinary-permission Android remote research APP

Package `dev.anyremote.research.remote`, target SDK 36 / minimum 33. This is a debug-only, local emulator experiment. The APK has INTERNET, RECORD_AUDIO, POST_NOTIFICATIONS and mediaProjection foreground-service permissions. It does not request shell, root or privileged virtual-display permissions. Accessibility and the optional real IME require separate user enablement; see [A11Y.md](A11Y.md).

The TCP connection carries fixture text, captured pixels and synthetic playback samples without authentication or encryption. Keep the host listener on local loopback and use the emulator alias `10.0.2.2`; this is not a production remote-control transport. No `adb forward` or `adb reverse` is used for APP traffic.

## Build and UI

```powershell
./experiments/android-remote/remote-app/Build-Remote.ps1
```

Uses SDK 36 `aapt2 compile/link`, `javac`, D8, zipalign and apksigner without Gradle. APK, SHA-256 manifest and the research signing key are written to ignored `artifacts/android-remote-20261013/remote-build/`. Building does not install or operate a device.

Open the APP and keep it foreground to connect. Host defaults to `10.0.2.2`, port `28200`. Tap **连接实验 Host**, grant audio/notification permissions with **授予音频及通知权限**, and choose:

- **授权整屏投影** requests `MediaProjectionConfig.createConfigForDefaultDisplay()` on API 34+; API 33 uses its full-screen capture consent.
- **授权单 APP / 系统选择器** opens the default system selector. The user must actually choose an APP to establish a single-APP test; the button label alone is not evidence of selection.
- **停止投影** releases display / ImageReader / cached frame / audio and ends the foreground service. A subsequent projection requires new consent through the UI. Token state is not persisted or reused for reconnect.

The mediaProjection FGS starts after consent, before obtaining MediaProjection. `onStop`, captured-content resize and visibility callbacks are logged. Resize updates the existing VirtualDisplay and replaces the ImageReader surface, without reusing consent for another display. Before projection starts, a TCP thread alone is not a guarantee of background lifetime.

## JSON-lines protocol

The APP initiates TCP to the host. Each message is one UTF-8 JSON line. Every host command needs an `id` and `op`. Normal completion is `{type:"response",connectionId,id,ok,result}`; errors include `ok:false,error`. Identifiers remain the original JSON value. Hello is `{type:"hello",connectionId,role:"remote",uid,pid,package}`. The APP generates a fresh UUID `connectionId` for every socket, including automatic reconnects; correlate a request using `(connectionId,id)`, since a restarted host can reuse ids. Frame and audio messages also include that connection ID. Events are `{type:"event",event,eventScope,connectionId,transportQueued,elapsedRealtimeMs,wallTimeMs,uid,pid,...}` and are also persisted in APP-private `files/remote-events.jsonl` and Android logcat tag `AnyRemoteRemote`.

| Command | Arguments / result |
| --- | --- |
| `status` | Network endpoint/identity, projection/frame/audio state, accessibility and IME connection state |
| `capture` | Optional `format:"png"` (default) or `"jpeg"`, JPEG `quality:1..100`. Sends `{type:"frame",id,format,data:<base64>,width,height,timestampNs}` then response metadata. Uses the latest cached frame; fails explicitly if no frame is available. |
| `projection-stop` | Ends current projection and audio. No consent is reused. |
| `projection-reuse` | `kind:"create-vd"` (default) attempts a second createVirtualDisplay on the active object; `kind:"token"` calls getMediaProjection with the consumed consent and attempts creation. Response reports `rejected`, stage and exception. This deliberately probes framework rejection and may affect the active projection; obtain fresh consent afterward. |
| `launch-fixture` | `package` defaults to Alpha, allows only Alpha/Beta. `activity` defaults to `dev.anyremote.research.fixture.MainActivity`. Uses ordinary startActivity + NEW_TASK; a returned request does not prove background-launch acceptance. Verify fixture lifecycle/dumps. |
| `audio-start` | Required `uids:[...]`, restricted to installed Alpha/Beta UIDs. Optional `usages:[...]` or scalar `usage` (default USAGE_MEDIA=1), `durationSeconds:1..30` (default 10). RECORD_AUDIO and active projection required. |
| `audio-stop` | Stops AudioRecord and waits up to two seconds for worker release; reports remaining active state instead of claiming completion if release is still pending. |
| `a11y-*`, `ime-*`, `native-ime-*` | Delegated on main thread to the services described in A11Y.md. Command success is not proof that target content changed; verify fixture events. |

Example commands:

```json
{"id":"frame-1","op":"capture"}
{"id":"audio-alpha","op":"audio-start","uids":[10150],"durationSeconds":10}
{"id":"reuse-1","op":"projection-reuse","kind":"create-vd"}
{"id":"set-cn","op":"a11y-set-text","package":"dev.anyremote.research.alpha","editable":true,"text":"中文远程输入"}
```

Audio output is PCM16 little endian, mono, 48 kHz. Each chunk is `{type:"audio",id,data:<base64>,frames,sampleRate:48000,channels:1,encoding:"pcm16le",sequence,rms}`. RMS is normalized to full-scale 1.0. `audio-start` completes asynchronously under its original id with total frames/samples/chunks/RMS, elapsed time and stop reason. `audio-stop` additionally responds to its own id. Default capture is bounded to ten seconds; this APP does not itself generate the source tone. The fixture tone source and its capture policy must be configured separately. Matching UID does not override source capture policy, usage eligibility or framework restrictions.

## Lifetime and evidence boundaries

Connection establishment has a five-second timeout. Transport failure produces explicit events and retries after one second; a thirty-second read timeout reports idle and preserves the live socket. Outgoing queue is bounded to 48 messages; overflow retires that socket and rejects subsequent sends. Old queued messages are discarded on reconnect. A request captures its originating output when read, before dispatch on the main thread. Replies, capture frames, audio chunks, audio completion and gesture completion/cancellation remain bound to that output even when a newer socket is connected. Local UI commands have no network reply destination.

Request events have `eventScope:"request"`, their original `connectionId` and `requestId`; an old callback after disconnect is logged locally with `transportQueued:false` and is never forwarded to the new host. Lifecycle events and unsolicited accessibility/editor observations have `eventScope:"service"` and may be sent on the current connection. IME selection observations additionally identify the preceding edit with `precedingConnectionId` plus `precedingRequestId`; `correlation:"observed_after_not_causal_ack"` still means they are observations, not completion acknowledgements. `lastGesture` state carries the gesture's original connection ID, even when queried after reconnect. `transportQueued:true` proves only local enqueue, not delivery or host receipt.

Network loss stops audio owned by that connection; a delayed loss callback from an old socket cannot stop audio started by a replacement socket. Current projection remains until the user, host, Android or service destruction stops it. Its latest frame can then be requested after reconnect. Stopped projection cannot be revived by reconnect. Audio worker owns AudioRecord release; capture has a sample limit and a hard deadline that interrupts blocked reads. Android can still kill the process; this experiment does not claim durable unattended operation.

Accessibility gestures already accepted by Android are not cancellable through the network disconnect API; keep gesture durations bounded. The real IME uses its current editor connection and is separate from the accessibility input connection. Neither source API acceptance nor cached frame availability proves that the app under test received the intended content.

## Connection isolation checks

The host-JVM check exercises the actual `ConnectionOutput` used by the APP: late callback output after retirement, a replacement socket reusing request id `1`, overflow closing only its own socket, and retirement concurrent with a producer. It does not emulate Android audio or gesture callbacks.

```powershell
$checkClasses = Join-Path (Get-Location) 'artifacts/android-remote-20261013/remote-build/connection-checks'
New-Item -ItemType Directory -Path $checkClasses -Force | Out-Null
& 'C:/Program Files/Android/Android Studio/jbr/bin/javac.exe' -encoding UTF-8 -d $checkClasses experiments/android-remote/remote-app/src/dev/anyremote/research/remote/ConnectionOutput.java experiments/android-remote/remote-app/checks/ConnectionOutputTest.java
if ($LASTEXITCODE -ne 0) { throw 'Connection boundary test compilation failed' }
& 'C:/Program Files/Android/Android Studio/jbr/bin/java.exe' -cp $checkClasses dev.anyremote.research.remote.ConnectionOutputTest
if ($LASTEXITCODE -ne 0) { throw 'Connection boundary test failed' }
```

For an Android reconnect acceptance run, record the first hello's connection ID, start fixture audio or a bounded gesture, and close that host socket before completion. Accept the APP's retry and send a new command using the same request ID. Verify that the replacement receives only its own request results/chunks; the old completion, if it occurs after retirement, appears only in private logs with the old connection ID and `transportQueued:false`. Service observations on the replacement are permitted and must not be interpreted as a reply. A new audio capture must survive any delayed loss notification from the first socket. Capture completion is timing dependent; retain only a run whose private event log proves it crossed retirement. Source/build and the host-JVM checks do not by themselves establish this Android runtime acceptance.
