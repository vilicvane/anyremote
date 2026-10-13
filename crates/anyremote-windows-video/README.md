# anyremote-windows-video

MIT-licensed Windows H.264 encoding/decoding over owned D3D11 images. Intended
for current, fully featured Windows with Media Foundation installed. Uses
`anyremote-windows-graphics`; it does not depend on capture, window control,
network transport, or the AnyRemote research repository.

The input and output are premultiplied BGRA images on one shared `Arc<Device>`.
Color uses BT.709 limited-range NV12 (lossy 4:2:0); alpha is lossless and separate.
The encoder pads odd dimensions by repeating edges; the decoder crops back to
the exact visible dimensions. Arbitrary RGB cannot round-trip exactly through
H.264 or 4:2:0, even when alpha is exact.

```no_run
use anyremote_windows_graphics::{Device, DevicePolicy, PixelFormat};
use anyremote_windows_video::*;
use std::time::{Duration, Instant};

# fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
let device = Device::new(DevicePolicy::Hardware)?;
let description = StreamDescription { stream_id: 1, generation: 1, size: [640, 360] };
let mut encoder = Encoder::new(device.clone(), description, EncoderOptions::default())?;
let mut decoder = Decoder::new(device.clone(), DecoderOptions::default())?;
let pixels = vec![255; 640 * 360 * 4];
let image = device.upload(PixelFormat::Bgra8, description.size, &pixels, 640 * 4)?;
let cancel = Cancellation::new()?;
let packet = encoder.encode(&image,
    FrameTiming { timestamp_100ns: 0, duration_100ns: 166_667 },
    Wait { deadline: Instant::now() + Duration::from_secs(3), cancellation: &cancel })?;
let frame = decoder.decode(&packet,
    Wait { deadline: Instant::now() + Duration::from_secs(3), cancellation: &cancel })?;
assert_eq!(frame.image().size(), [640, 360]);
# Ok(())
# }
```

## Ownership, threads and backpressure

Encoders and decoders are deliberately `!Send`/`!Sync`: create, call and drop
each codec on the same MTA-compatible thread. Each owns balanced COM/Media
Foundation initialization. Creation on a thread already initialized as STA fails
explicitly. The shared graphics device and its immediate-context lock coordinate
capture, conversion and codec access. Do not call a codec while retaining that
context lock. A codec has no worker or packet queue. One mutable call accepts
one picture and produces its matching output; it does not wait for a future
frame, batch frames or use B-frame reordering. An incompatible MFT fails this
contract instead of silently accumulating latency.

Input GPU images remain borrowed for the encode call. Outputs have independent
ownership; retaining a decoded frame never retains an MFT sample from its pool.
The application controls scheduling and queue capacity. Discard stale raw frames
before encoding. Dropping encoded reference frames requires requesting an IDR
and resynchronizing the decoder; an arbitrary subsequent P-frame is not usable.

Every encode/decode receives an absolute deadline and a cloneable cancellation
event. Asynchronous native event waits use a bounded single slot and wake on
cancellation without a polling timer. Deadlines bound these waits, not Windows
driver calls: synchronous COM calls, GPU readback, initialization and destruction
cannot be forcibly interrupted. Once cancellation is signalled it stays set;
create a fresh `Cancellation` for a later operation. Drop closes callback state
before flushing/stopping the transform and releasing its MF runtime. There is no
background task that continues processing application frames after Drop.

## Stream state and recovery

`StreamDescription` carries a nonzero logical stream ID, strictly increasing
encoder generation and visible dimensions. `EncodedFrame` additionally carries
the nominal frame rate, sequence, 100 ns timestamp/duration, H.264 Annex B access
unit and alpha plane. Preserve them together across transport. `from_parts`
reconstructs this object without imposing a serialization format; apply transport
allocation limits before allocating its vectors. Windows decodes the bitstream;
elementary framing checks do not replace a codec security boundary.

The application binds stream IDs to its tracked windows or desktop sources.
Window lifetime, layout/capture revision, encoder generation and presentation
time are distinct. Moving a window does not inherently change its codec
generation. Resizing visible content, changing encoding options or rebuilding an
encoder does. A shared device replacement also requires recreating dependent
capture/conversion/codec resources. No library silently swaps this shared device.

- The first encoded frame and every requested keyframe contain IDR, SPS and PPS.
- Encoder timestamps strictly increase within a generation; sequences start at 1.
- `Encoder::reconfigure` requires the same stream ID and a newer generation.
  It constructs the replacement before retiring the previous codec. Failed
  initialization leaves the previous state intact. Success starts with IDR.
- A decoder binds to the first validated stream metadata. It rejects old
  generations, repeated sequences and nonincreasing timestamps without changing
  an otherwise valid reference chain. A same-generation format change is invalid.
  Observing a valid newer generation permanently retires the older generation,
  even if the new picture is missing its IDR or fails native decoding.
- A sequence gap, explicit `reset`, new generation or native decode failure
  requires a complete IDR. There is no hidden recovery timer or retry loop.
  Request a keyframe upstream; after a reset a later IDR in the same generation
  is sufficient. Create a new decoder to bind to another logical stream.
- Encoder preflight errors do not consume a sequence. Processing errors,
  including cancellation after processing starts, poison the encoder; use a new
  generation. Native decoder errors drop its reference chain.

`Error::kind` distinguishes rejected metadata, stale frames, required IDR,
cancellation, deadlines, recovery and device loss. `hresult` and the error source
chain retain native diagnostics when available. Limits bound individual frames,
samples and combined color/alpha packets; they are not a cap on a driver's
internal allocations or total process memory.

## Backend and alpha policy

`EncoderBackend::Hardware` enumerates actual hardware encoder MFTs; failure is
returned if none accepts the configuration. It never silently chooses software.
`Software` explicitly downloads NV12 for the Microsoft software encoder.
`DecoderBackend::D3d11` requests acceleration and requires GPU NV12 output; a
surface alone does not prove internal hardware execution, because Windows may
use software internally. `Software` explicitly decodes CPU NV12 then uploads it.
`backend_name` exposes the selected native path. A caller may intentionally retry
with different options and a new generation after recording the original error.

`AlphaMode::Preserve` tests opacity on the GPU, reading only the reduced result.
Opaque frames have no alpha payload. Nonopaque frames are unpremultiplied for
H.264 color and carry one uncompressed alpha byte per visible pixel; decoding
restores alpha and premultiplies RGB. This version does not perform sparse alpha
tiling or compression. Transparent high-resolution content therefore needs
substantial side-channel bandwidth. `Opaque` discards alpha and treats existing
RGB values as opaque; it does not composite against a chosen background.

## Independent and integrated examples

```powershell
cargo run -p anyremote-windows-video --example roundtrip -- software
cargo run -p anyremote-windows-video --example roundtrip -- hardware
cargo run -p anyremote-video-demo --bin roundtrip
```

The package example uses only generated pixels and prints native paths and a
readback result. The workspace's `demos/video` supplies multi-generation,
transparency, ownership and live capture/display fixtures, including an isolated
VM input-to-displayed-pixel acceptance entry. The demo is not a public crate
dependency. None of the examples creates a complete remote session or network
connection. Hardware capabilities and driver recovery still need validation on
each supported adapter; the automated checks do not inject a GPU driver reset.
