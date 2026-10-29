# anyremote-input

Transport-independent state machines for keyboard synchronization and pointer ownership. MIT licensed; no dependencies or OS calls.

```rust
use anyremote_input::{Keyboard, KeyboardEvent, KeyboardState};

let mut keyboard = Keyboard::new();
let reset = keyboard.reset()?;
let KeyboardEvent::KeyboardReset { epoch } = reset else { unreachable!() };
let batch = keyboard.prepare(&[reset])?;
// Transmit batch.events(); the receiver releases keys owned by this connection.
keyboard.acknowledge(batch.sequence(), &KeyboardState {
    epoch, synchronized: true, pressed: vec![],
})?;
# Ok::<(), anyremote_input::Error>(())
```

`RawKey::from_win32_message` preserves Set-1 scan codes, E0, repeat counts and left/right modifiers. It rejects text/IME messages. The state machine can also accept explicitly constructed `RawKey` values on other platforms.

## Integration contract

- Call `observe` for physical transitions, including those suppressed locally. Append returned commands to your ordered queue. A fresh connection, focus loss, view switch or uncertain send needs `reset`; discard unsent old commands.
- `prepare` freezes the expected state for one in-flight batch. Keep observing and queueing later transitions while it is in flight. Acknowledgment is compared to the sent snapshot, not to later local state.
- `KeyboardReceiver` validates epochs/order and owns only keys accepted by its `KeyboardBackend`. Send each batch's sequence and events to `apply`, then return that sequence and the actual `state()` even after a failure. This crate implements the receiving state machine; the backend supplies OS validation and injection.
- Failed acknowledgment disables forwarding; call `reset`. Old acknowledgments cannot enable a newer epoch. Held keys remain blocked until released. `reconcile_released` can clear missed releases after refocus but never invents remote DOWNs.
- `Buttons` records successful mouse injection. A failed release retains ownership for later cleanup. `ButtonBackend` must enforce desktop access and reject DOWNs held by another controller. Call `release_all` on disconnect; dropping a state value cannot inject releases.

## Receiving and releasing keys

`KeyboardReceiver::new(backend)` starts unsynchronized. A standalone reset must
increase the ownership epoch before any key transitions can be accepted. Normal
batch sequences must be consecutive; a newer reset may skip sequences discarded
by the sender. A failed reset consumes its epoch. Old sequences and older epochs
do not release or invalidate newer ownership, and accepted input is never replayed.

The backend is fixed for the receiver's lifetime. It validates the target before
each DOWN/repeat using only currently accepted ownership, maps new keys through
the target keyboard layout, and rejects
keys already held outside this connection. The receiver preserves the first DOWN
identity for matching UPs, even when layouts change. It retains the complete
nonzero Win32 repeat count and records one owned key for a partially accepted DOWN.
Backend insertion reports an exact accepted prefix; an error means zero accepted
transitions. An IPC timeout with unknown acceptance needs a separate recovery path
and cannot be represented as an ordinary zero-acceptance error.

Ordinary owned UPs use `ensure_owned_up`, which defaults to the same target
validation. A whole-desktop backend can instead validate the original input
context with `ensure_release`, so a menu-ending DOWN does not invalidate its
matching UP. This never grants a new DOWN or an unowned release; native release
failure still retains ownership and disables synchronization.

Any current-batch failure disables forwarding and attempts owned releases in
reverse press order. `ReceiveError` retains the original cause and any cleanup
failure. Only confirmed releases remove ownership. `release_all` attempts all
remaining keys and keeps failed releases visible in `state().pressed`; success
still requires a newer reset before typing. Do not retry the failed DOWN or the
unaccepted suffix of repeated input.

Call `release_all` on disconnect, focus loss and target/view changes. Release
eligibility must concern the original session and desktop, so closing the target
window does not prevent cleanup. Keep the old receiver until cleanup succeeds;
then create a receiver for the new target or connection and perform a fresh reset.
The host separately validates connection identity and window lifetime/geometry:
an input epoch is not a window identity. Neither `Drop` nor this library schedules
native cleanup automatically. Target checks cannot make OS injection atomic with
respect to other sources of input or a concurrent desktop change.

Run `cargo run -p anyremote-input --example receiver` for a sender, receiver and
ACK exchange with a synthetic backend and no OS injection. The `keyboard` example
also shows the sender in isolation. `cargo test -p anyremote-input` exercises
queued/in-flight state, stale replies, sequence gaps, refocus, partial injection,
target invalidation and failed keyboard/pointer cleanup. No timer, wire encoding,
global state or runtime is imposed.

Version 0.1 is the initial public API; future 0.x minor releases may change it. No crates.io publication has been performed.
