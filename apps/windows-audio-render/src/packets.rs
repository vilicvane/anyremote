use anyhow::{Context, Result, ensure};
use anyremote_session::audio::{FRAME_BYTES, MAX_FRAMES, PcmFrame, PcmHeader, SAMPLE_RATE};
use anyremote_windows_audio::Packet;

/// Split an authorized 48 kHz stereo capture packet into independently
/// expiring media payloads. Advance sequence only after all chunks validate.
pub fn split_capture(
    attachment: u64,
    generation: u64,
    sequence: &mut u64,
    packet: &Packet,
) -> Result<Vec<PcmFrame>> {
    ensure!(
        (1..=SAMPLE_RATE).contains(&packet.frames)
            && packet.pcm.len() == packet.frames as usize * FRAME_BYTES,
        "invalid native audio packet"
    );
    let mut next = *sequence;
    let mut out = Vec::new();
    for (index, pcm) in packet
        .pcm
        .chunks(MAX_FRAMES as usize * FRAME_BYTES)
        .enumerate()
    {
        let offset = index as u64 * u64::from(MAX_FRAMES);
        let frame = PcmFrame {
            header: PcmHeader {
                attachment,
                generation,
                sequence: next,
                frames: (pcm.len() / FRAME_BYTES) as u32,
                device_position: packet
                    .device_position
                    .checked_add(offset)
                    .context("audio position overflow")?,
                qpc_100ns: if packet.timestamp_valid {
                    packet
                        .qpc_100ns
                        .checked_add(offset * 10_000_000 / u64::from(SAMPLE_RATE))
                        .context("audio timestamp overflow")?
                } else {
                    packet.qpc_100ns
                },
                timestamp_valid: packet.timestamp_valid,
                discontinuity: packet.discontinuity && index == 0,
                silent: packet.silent,
            },
            pcm: pcm.to_vec(),
        };
        frame.validate()?;
        next = next.checked_add(1).context("audio sequence exhausted")?;
        out.push(frame);
    }
    *sequence = next;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn advancing_positions_preserves_clock_gaps_and_sequence_is_atomic_on_error() {
        let mut packet = Packet {
            frames: 1440,
            pcm: vec![0; 1440 * FRAME_BYTES],
            device_position: 42,
            qpc_100ns: 600_000,
            timestamp_valid: true,
            silent: true,
            discontinuity: true,
        };
        let mut sequence = 4;
        let frames = split_capture(1, 3, &mut sequence, &packet).unwrap();
        assert_eq!(sequence, 6);
        assert_eq!(
            (frames[0].header.frames, frames[1].header.frames),
            (960, 480)
        );
        assert_eq!(frames[1].header.device_position, 1002);
        assert_eq!(frames[1].header.qpc_100ns, 800_000);
        assert!(frames[0].header.discontinuity && !frames[1].header.discontinuity);
        assert!(
            frames
                .iter()
                .all(|p| p.header.silent && p.header.attachment == 1 && p.header.generation == 3)
        );
        packet.qpc_100ns = u64::MAX;
        assert!(split_capture(1, 3, &mut sequence, &packet).is_err());
        assert_eq!(sequence, 6);
        packet.timestamp_valid = false;
        assert!(
            split_capture(1, 3, &mut sequence, &packet)
                .unwrap()
                .iter()
                .all(|f| !f.header.timestamp_valid)
        );
    }
}
