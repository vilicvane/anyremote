//! Nonblocking Windows remote text sessions backed by a separately installed TIP.
#![doc = include_str!("../README.md")]

pub use anyremote_text::*;

#[cfg(windows)]
mod agent;
#[cfg(windows)]
mod attributes;
#[cfg(windows)]
mod bridge;
#[cfg(windows)]
mod fault;
#[cfg(windows)]
mod ipc;
#[cfg(windows)]
mod session;
#[cfg(windows)]
mod uia;

#[cfg(windows)]
pub use session::{Cleanup, Error, Event, Options, Session, TransientProfileLease};

#[cfg(windows)]
pub(crate) const CLSID: windows::core::GUID =
    windows::core::GUID::from_u128(0xe09d810a_12eb_4381_9a61_11e23ac0f66d);
#[cfg(windows)]
pub(crate) const PROFILE: windows::core::GUID =
    windows::core::GUID::from_u128(0x760043d7_e16f_431a_a763_1188ca98103b);

/// Private implementation ABI for the exactly matching deployment package.
/// This module is not a stable interface and is not intended for consumers.
#[cfg(windows)]
#[doc(hidden)]
pub mod service_support {
    pub const ABI_VERSION: u32 = 3;
    pub use crate::agent::{can_unload, class_object, hook};
    pub const CLSID: windows::core::GUID = crate::CLSID;
    pub const PROFILE: windows::core::GUID = crate::PROFILE;
}
