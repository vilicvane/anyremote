//! Low-latency H.264 streams over shared owned D3D11 images.
#![cfg(windows)]
#![doc = include_str!("../README.md")]

mod codec;
mod model;
mod stream;

pub use codec::Cancellation;
pub use model::*;
pub use stream::{Decoder, Encoder, probe_d3d11_decoder, probe_hardware_encoder};
