use crate::Reject;

/// RDPEWA HRESULT followed by a little-endian API version or BOOL.
pub fn capability_response(value: u32) -> Vec<u8> {
    [0u32.to_le_bytes(), value.to_le_bytes()].concat()
}
/// Explicit user decline, unsupported requirements or invalid bytes complete the
/// native channel with a failing HRESULT and no invented authenticator output.
pub fn failure_response(reason: Reject) -> Vec<u8> {
    reason.hresult().to_le_bytes().to_vec()
}
