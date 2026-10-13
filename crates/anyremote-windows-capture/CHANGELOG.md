# Changelog

## Unreleased

- Document unbounded synchronous Windows teardown and add a VM-only source-close
  race reproducer with matched native close-order controls.
- Share D3D11 devices and owned frame images through `anyremote-windows-graphics`.
- Add `Capture::start_with_device`, `Frame::image` and `Frame::into_image`.

## Unreleased

- Preserve test crate documentation when its Windows-only code is disabled.
- Rename the unpublished package to `anyremote-windows-capture` to make its
  Windows-only runtime explicit.
- Recover a complete first frame when a static window grows beyond the WGC
  buffer. Replace the frame pool and capture session while preserving capture
  settings, event notifications, and ownership of frames already returned.
- Keep reporting capture failure if rebuilding the producer fails, rather than
  returning an empty pool indefinitely.

## 0.1.0

Initial extraction from the AnyRemote Windows research implementation.
