//! Shared Windows D3D11 devices, owned images and GPU color/alpha operations.
#![cfg(windows)]
#![doc = include_str!("../README.md")]

mod color;
mod device;
mod error;
mod image;

pub use color::ColorConverter;
pub use device::{Device, DeviceKind, DevicePolicy};
pub use error::{Error, ErrorKind};
pub use image::{Image, PixelFormat};
