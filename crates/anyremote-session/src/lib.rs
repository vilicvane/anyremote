//! Internal session protocol, ownership state and authenticated QUIC channels.
#![forbid(unsafe_code)]

pub mod audio;
pub mod drag_feedback;
pub mod exchange;
pub mod media;
pub mod protocol;
pub mod state;
pub mod transport;

pub use protocol::*;
pub use state::SessionState;
pub use transport::{
    AudioSender, Identity, Link, MediaPacket, MediaReceiver, MediaSender, Server, connect,
    generate_identity_pair, read_message, write_message,
};
