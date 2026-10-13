# Windows video acceptance

These two programs consume the public graphics, video, capture and input APIs.
They do not depend on the research repository or implement a network protocol.

```powershell
cargo run -p anyremote-video-demo --bin roundtrip -- --out synthetic-hardware.json
cargo run -p anyremote-video-demo --bin roundtrip -- --software --out synthetic-software.json
```

`roundtrip` uploads known premultiplied BGRA patterns, crops them on the GPU,
encodes and decodes 48 frames across four size generations, and reads back the
result for verification. It includes black/white flashes, opaque/sparse/dense
alpha, odd dimensions, requested IDRs and a return to the original size. Alpha
must match exactly. Color uses an explicit bound for these test patterns because
H.264 NV12 is lossy 4:2:0. Retained images must remain unchanged as subsequent
frames decode and after both codecs are dropped. No desktop capture or native
input occurs in this program. Hardware is required by default; `--software`
explicitly chooses software Media Foundation codecs, while GPU conversion still
uses the shared hardware graphics device.

The second program runs only on the `ANYREMOTE-LAB` VM's active interactive
desktop, using ordinary user privileges:

```powershell
cargo run -p anyremote-video-demo --bin capture_roundtrip -- --out capture-hardware.json
cargo run -p anyremote-video-demo --bin capture_roundtrip -- --software --out capture-software.json
```

It creates two temporary borderless windows. The source receives F24 through
`InputController`, then paints the opposite black/white state. WGC captures the
source; the GPU frame passes through H.264 and a DXGI swapchain in the viewer.
A second WGC capture verifies nine actual viewer pixels, including newly exposed
edges after resize. Source and capture ownership stay on a thread that dispatches
Windows messages between operations and during capture waits. Both windows use
PMv2 physical coordinates; the viewer does not activate. Input is released and
source-close notification is verified before the owned resources are destroyed.

Each report records sizes, generations, timestamps, NAL/keyframe information or
pixel evidence. `--out` creates a new file and refuses to overwrite an existing
report. Failure is a nonzero process exit. Capture/readback diagnostics add work,
so the timing fields are diagnostic observations, not performance benchmarks or
input-to-photon measurements. Deadline waits only bound failures; there is no
periodic capture, synthetic repaint timer or unbounded queue. The codec API is
synchronous with one outstanding operation; this demo does not claim to validate
network congestion or transport backpressure.

## Local acceptance, 2026-10-13

- Host synthetic hardware and software paths each passed 48 frames across
  640×360, 641×361, 1001×1001 and back to 640×360. Maximum RGB MSE was 1.200
  for NVIDIA H.264 MFT and 1.056 for Microsoft software H.264; every alpha byte
  matched. Evidence: [hardware](../../artifacts/windows-video-20261013/host-hardware-02.json)
  and [software](../../artifacts/windows-video-20261013/host-software-02.json).
- The VM's explicit software path passed eight native input changes, both odd
  sizes, source and displayed nine-point pixel checks, source-close notification
  and zero remaining owned keys. [Result](../../artifacts/windows-video-20261013/run-03/result.json)
  and [process/task cleanup](../../artifacts/windows-video-20261013/run-03/cleanup.json).
- The migrated capture ownership test separately passed initial capture,
  complete resized pixels, source close and retained-frame readback after the
  capture/window were closed. Its own fixture now explicitly shows the window
  even when a background task starts it hidden.
  [Result](../../artifacts/windows-video-20261013/run-06/result.json).
- VM hardware encoding remains unverified in this run: activation of the
  registered NVIDIA H.264 MFT returns `0x8000FFFF` before configuration, including
  a standalone synthetic run. The signed MFT DLL exists; AppSandbox still reports
  a configured RTX 5090 GPU partition, while guest video-controller enumeration
  does not list NVIDIA. These observations do not establish the underlying cause.
  [Activation failure](../../artifacts/windows-video-20261013/run-04/result.json),
  [guest diagnostics](../../artifacts/windows-video-20261013/vm-hardware-diagnostic.json),
  [AppSandbox configuration](../../artifacts/windows-video-20261013/appsandbox-gpu-state.json).
  No VM configuration, driver or existing service was changed.

An initial real-codec test exposed a wrong native VARIANT type for forced IDR;
the codec now sends the documented unsigned integer and verifies actual NAL
output. Earlier failures remain in the ignored artifacts directory. Evidence
paths are local records, not build or runtime dependencies.
