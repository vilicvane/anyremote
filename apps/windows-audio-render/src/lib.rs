//! Product-private WASAPI playback for an authorized remote audio generation.
//! The caller owns access control and the worker thread. Output is always
//! 48 kHz stereo PCM16. No microphone is opened by this package.
#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::{Endpoint, Playback};
#[cfg(windows)]
mod packets;
#[cfg(windows)]
pub use packets::split_capture;
#[cfg(windows)]
mod codec;
#[cfg(windows)]
pub use codec::{AppDecoder, AppEncoder};

#[cfg(any(windows, test))]
mod queue;
