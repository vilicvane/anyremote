//! Run the real sender/receiver/acknowledgment flow with a synthetic backend.
use anyremote_input::{KeyIdentity, Keyboard, KeyboardBackend, KeyboardReceiver, RawKey};
use std::convert::Infallible;

struct RecordedInput;

impl KeyboardBackend for RecordedInput {
    type Error = Infallible;

    fn ensure_target(&self, _owned: &[KeyIdentity]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn ensure_release(&self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn key_code(&self, key: KeyIdentity) -> Result<u16, Self::Error> {
        Ok(key.virtual_key)
    }

    fn is_down(&self, _key_code: u16) -> Result<bool, Self::Error> {
        Ok(false)
    }

    fn insert(&mut self, key: KeyIdentity, down: bool, count: u16) -> Result<u16, Self::Error> {
        println!("Synthetic injection: {key:?}, down={down}, count={count}");
        Ok(count)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut sender = Keyboard::new();
    let mut receiver = KeyboardReceiver::new(RecordedInput);

    let reset = sender.reset()?;
    let batch = sender.prepare(&[reset])?;
    let state = receiver.apply(batch.sequence(), batch.events())?;
    sender.acknowledge(batch.sequence(), &state)?;

    let raw = RawKey::from_win32_message(0x100, 0x41, 1 | (0x1e << 16))?;
    let event = sender.observe(raw, true)?.expect("synchronized DOWN");
    let batch = sender.prepare(&[event])?;
    let state = receiver.apply(batch.sequence(), batch.events())?;
    sender.acknowledge(batch.sequence(), &state)?;
    println!("Confirmed pressed keys: {:?}", state.pressed);

    // Focus loss releases owned native keys. Both ends must cross the reset
    // barrier before forwarding again; local keys still held remain blockers.
    receiver.release_all()?;
    let reset = sender.reset()?;
    let batch = sender.prepare(&[reset])?;
    let state = receiver.apply(batch.sequence(), batch.events())?;
    sender.acknowledge(batch.sequence(), &state)?;
    println!("After focus reset: {state:?}");

    receiver.release_all()?;
    Ok(())
}
