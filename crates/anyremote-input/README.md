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
- The receiver must release only its own injected keys, validate epochs/order, apply transitions, and return its actual resulting `KeyboardState`. This crate does not implement OS keyboard injection or the receiving keyboard controller.
- Failed acknowledgment disables forwarding; call `reset`. Old acknowledgments cannot enable a newer epoch. Held keys remain blocked until released. `reconcile_released` can clear missed releases after refocus but never invents remote DOWNs.
- `Buttons` records successful mouse injection. A failed release retains ownership for later cleanup. `ButtonBackend` must enforce desktop access and reject DOWNs held by another controller. Call `release_all` on disconnect; dropping a state value cannot inject releases.

Run `cargo run -p anyremote-input --example keyboard` for a complete synthetic flow. `cargo test -p anyremote-input` exercises queued/in-flight state, stale replies, refocus and failed pointer cleanup. No timer, wire encoding, global state or runtime is imposed.

Version 0.1 is the initial public API; future 0.x minor releases may change it. No crates.io publication has been performed.
