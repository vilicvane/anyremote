# Changelog

## 0.1.0

- Add bounded desktop discovery with shared strong window identities, physical
  geometry, native relationships/styles/class/z-order and explicit access gaps.
- Add explicit input scopes for modal/menu windows with one keyboard/button
  owner, authorized capture cancellation and cleanup before scope removal.
- Add explicit `begin_click`: a fresh reset and one real positioned DOWN, with
  background eligibility limited to this transaction, strong owner-family
  topmost restoration, and no post-DOWN reset or activation claim.
- Expose a borrowed auto-reset change event for native message loops without an extra polling thread.

- Track native window lifetimes with process handles, private cookies and event-driven invalidation.
- Separate position, layout and input revisions in physical-pixel snapshots.
- Adapt receiver-side keyboard and pointer ownership to Windows input with explicit cleanup.
