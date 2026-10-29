# Changelog

## Unreleased

- Distinguish owned UP validation from new DOWN eligibility, so desktop backends
  can finish a menu-ending key without requiring the former foreground target.
- Add the transport-independent `KeyboardReceiver` with a fixed injection backend,
  ordered-batch validation, reset barriers and actual ownership acknowledgments.
- Preserve original key identities and full repeat counts; report partial
  acceptance and retain failed releases through target changes and disconnects.
- Add a synthetic sender/receiver example and regression coverage for delayed
  packets, sequence gaps, target invalidation and incomplete native cleanup.

## 0.1.0

Initial extraction from the AnyRemote Windows research implementation.
