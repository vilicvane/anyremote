mod agent;
pub mod bridge;
pub mod ipc;
pub mod model;
pub mod registration;

use windows::core::GUID;
pub const CLSID: GUID = GUID::from_u128(0x25a8e938_4b4f_43fc_bf2c_a67cb027d0aa);
pub const PROFILE: GUID = GUID::from_u128(0x769f52d4_6408_47cb_986a_5475d459c4ae);
pub const LANGUAGE: u16 = 0x0409;
mod attributes;
