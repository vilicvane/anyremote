# Changelog

## 0.1.0

- Add `InputController::set_targets_preserving_root_drag` for applications that
  refresh a window family during a held drag on its primary window.

- Add `InputController::try_move_held_pointer` to distinguish a submitted
  movement from a held gesture awaiting a fresh window observation.
- Add `try_move_held_pointer_within_client` for clients that constrain ordinary
  motion while retaining the intended drop location across a system handoff.
- Subscribe to drag and drop-target events on the selected window so providers
  that report drag activity on demand can participate in same-window drops.
- Add event-driven monitor lifetimes, topology snapshots and explicit selected-monitor
  desktop input sharing the existing coordinated keyboard/button owner and quarantine.
- Retire display identities after delivered topology notifications, including equal-geometry
  ABA changes, and preserve stale-display-independent cleanup for accepted input.
- Add read-only display observations without a notice window for supervised capture
  children; these native facts carry no lifetime identity or input authorization.
- Route desktop input through retained native menu/capture owners, including hidden
  owners; allow reset without focus and finish owned key UPs after a menu closes.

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
