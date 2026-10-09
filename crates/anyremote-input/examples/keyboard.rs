//! Run a complete reset, raw key press and acknowledgment without OS injection.
use anyremote_input::{Keyboard, KeyboardEvent, KeyboardState, RawKey};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut keyboard = Keyboard::new();
    let reset = keyboard.reset()?;
    let KeyboardEvent::KeyboardReset { epoch } = reset else {
        unreachable!()
    };
    let batch = keyboard.prepare(&[reset])?;
    // Send batch.events() in order; the receiver releases its owned keys first.
    keyboard.acknowledge(
        batch.sequence(),
        &KeyboardState {
            epoch,
            synchronized: true,
            pressed: vec![],
        },
    )?;
    let raw = RawKey::from_win32_message(0x100, 0x41, 1 | (0x1e << 16))?;
    let event = keyboard.observe(raw, true)?.expect("synchronized press");
    let batch = keyboard.prepare(&[event])?;
    keyboard.acknowledge(
        batch.sequence(),
        &KeyboardState {
            epoch,
            synchronized: true,
            pressed: vec![raw.key],
        },
    )?;
    // A focus change invalidates the old queue and requires a release/reset.
    let reset = keyboard.reset()?;
    println!("Next command: {reset:?}");
    Ok(())
}
