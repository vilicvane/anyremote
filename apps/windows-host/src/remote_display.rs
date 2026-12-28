//! Loopback RDP multi-monitor and Per-Monitor DPI workspace display control.
pub(crate) type EpochEnded = crate::windows_session::DisplayEpochEnded;

mod rdp_twin;
pub(crate) use rdp_twin::{
    DisplayPipeReply, DisplayPipeRequest, MAX_DISPLAY_PIPE_PACKET_BYTES, RdpTwinDisplays,
};

pub(crate) const MAX_PATHS: usize = 8;

const STANDARD_PERCENT: &[u32] = &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

pub(crate) fn twin_scale_percent(dpi: u32) -> u32 {
    let clamped = dpi.clamp(96, 480);
    *STANDARD_PERCENT
        .iter()
        .min_by_key(|&&percent| {
            let effective = (percent * 96 + 50) / 100;
            (effective.abs_diff(clamped), std::cmp::Reverse(percent))
        })
        .expect("non-empty STANDARD_PERCENT")
}

pub(crate) fn twin_effective_dpi(dpi: u32) -> u32 {
    (twin_scale_percent(dpi) * 96 + 50) / 100
}

pub(super) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
