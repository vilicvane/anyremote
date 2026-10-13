# anyremote-windows-graphics

Shared D3D11 devices, owned GPU images, and fixed color/alpha operations for
current Windows. MIT licensed. No capture source, codec, wire format or runtime
is selected by this crate.

```rust,no_run
# #[cfg(windows)] {
use anyremote_windows_graphics::{ColorConverter, Device, DevicePolicy, PixelFormat};
let device = Device::new(DevicePolicy::Hardware)?;
let pixels = [32_u8, 128, 220, 255].repeat(17 * 19);
let image = device.upload(PixelFormat::Bgra8, [17, 19], &pixels, 17 * 4)?;
let converter = ColorConverter::new(device.clone())?;
let nv12 = converter.to_nv12(&image, [18, 20])?;
let restored = converter.to_bgra(&nv12)?.crop([0, 0], image.size())?;
let diagnostic_pixels = restored.readback()?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Device::new` returns an `Arc<Device>` shared by capture, conversion, encoding
and presentation. `Hardware` requires a native adapter; `Warp` explicitly uses
software rendering; `HardwareOrWarp` permits fallback only at device creation.
`kind()` reports the selected implementation. A supported device does not imply
every codec or video operation is available. Hardware creation requests BGRA
and video support. No device is silently replaced after loss.

The device owns the immediate context and its native D3D multithread lock.
`with_context` serializes native consumers with this crate's operations and
releases the lock on panic. `Device`, `Image` and `ColorConverter` are Send and
Sync; the crate does not initialize COM apartments or own a worker thread.
Other native components may impose their own apartment requirements. Native
context operations belong inside `with_context`; do not retain a context for
unlocked use. Conversion clears graphics bindings, so a native renderer must
establish its own pipeline state before drawing.

Every upload, `copy_from`, `copy_owned` or conversion allocates a distinct
texture. Images keep their device alive, while clones and `crop` share stable
pixels. `copy_from` copies a native source array slice and does not keep a
capture-pool or decoder-sample lease. The producer's acquisition/synchronization
contract must be satisfied before calling it; capture-specific shared-surface
synchronization belongs to the capture crate. Cross-device source textures are
rejected with `DeviceMismatch`; there is no hidden transfer through CPU memory.
Native accessors are for compatible GPU consumers: respect origin/size and do
not mutate pixels while another consumer uses them.

BGRA8, R8 and NV12 support explicit upload and blocking readback. Upload pitch
is bytes per row. NV12 has all Y rows followed by interleaved UV rows, both with
the same pitch; its dimensions and crop origin must align to 2x2 chroma cells.
Readback strips row padding and returns only the image crop. GPU operations are
queued, while readback waits for their completion. The crate adds no pacing
timer or unbounded work queue. Native context submission is serialized, but
the caller remains responsible for bounding the number of in-flight images.

`ColorConverter::to_nv12` consumes **straight** BGRA RGB, ignores alpha, and
repeats visible edges to fill an explicitly supplied even coding size. It uses
BT.709 nonlinear coefficients and limited range (Y 16–235, UV 16–240). Each UV
sample averages a 2x2 RGB block. `to_bgra` produces opaque BGRA using the exact
containing chroma sample (`pixel / 2`), preserving the explicit research decoder
sampling behavior around text edges. Neither operation does HDR, gamma or
arbitrary color-profile conversion. No implicit video-processor color policy
or CPU conversion fallback is used.

For premultiplied content, call `is_opaque`, then, when needed,
`unpremultiply` before color conversion and `extract_alpha` for an independent
R8 plane. `restore_alpha` takes straight BGRA and R8 to produce premultiplied
BGRA. Alpha extraction is exact; RGB division/multiplication can round to 8-bit
storage, and zero-alpha RGB is set to zero. `is_opaque` accepts BGRA8 or R8 and
reduces entirely on the GPU before reading one byte. It waits for the GPU but
does not read the complete alpha plane. Alpha compression, sparse updates and
transport representation are outside this crate.

Errors provide a stable category, failing operation and original Windows
HRESULT/source when available. `DeviceLost` requires rebuilding the device and
dependent resources; the library does not retry using a different adapter.
Void D3D submission calls are followed by a removal-status query, which does
not promise that future asynchronous GPU work has completed successfully.

Run `cargo run -p anyremote-windows-graphics --example convert -- hardware` or
explicitly select `warp`. Both paths use synthetic pixels and open no window.
`cargo test -p anyremote-windows-graphics` exercises WARP ownership, array
slices, stride/crop validation, planar copies, cross-device rejection, BT.709
coefficients/chroma boundaries, GPU padding, exact alpha and concurrent context
access. These tests do not claim codec or compositor acceptance.

Version 0.1 is an initial API. No crates.io publication has been performed.
