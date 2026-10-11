# Changelog

## Unreleased

- Recover a complete first frame when a static window grows beyond the WGC
  buffer. Replace the frame pool and capture session while preserving capture
  settings, event notifications, and ownership of frames already returned.
- Keep reporting capture failure if rebuilding the producer fails, rather than
  returning an empty pool indefinitely.

## 0.1.0

Initial extraction from the AnyRemote Windows research implementation.
