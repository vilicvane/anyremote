//! One encoder/decoder per announced stream generation; no codec pacing timer.
#![allow(dead_code)]
use crate::audio_wire::{self, Encoded, Packet, Profile};
use anyhow::{Result, ensure};

pub struct Encoder {
    profile: Profile,
    opus: Option<opus::Encoder>,
    pending: Vec<i16>,
    first: u64,
    qpc: u64,
    flags: u32,
    pub lookahead: u32,
}
impl Encoder {
    pub fn new(profile: Profile) -> Result<Self> {
        let mut opus = if profile == Profile::Pcm {
            None
        } else {
            let mut enc = opus::Encoder::new(
                audio_wire::RATE,
                opus::Channels::Stereo,
                opus::Application::LowDelay,
            )?;
            enc.set_bitrate(opus::Bitrate::Bits(audio_wire::OPUS_BITRATE as i32))?;
            enc.set_vbr(false)?;
            Some(enc)
        };
        let lookahead = match opus.as_mut() {
            Some(e) => e.get_lookahead()? as u32,
            None => 0,
        };
        Ok(Self {
            profile,
            opus,
            pending: Vec::new(),
            first: 0,
            qpc: 0,
            flags: 0,
            lookahead,
        })
    }
    pub fn push(&mut self, packet: Packet, generation: u64) -> Result<Vec<Encoded>> {
        ensure!(
            packet.pcm.len().is_multiple_of(4),
            "Unaligned encoder input"
        );
        if self.profile == Profile::Pcm {
            return Ok(vec![Encoded {
                generation,
                first_frame: packet.first_frame,
                qpc_100ns: packet.qpc_100ns,
                flags: packet.flags,
                frames: packet.frames() as u32,
                data: packet.pcm,
            }]);
        }
        let frames = self.profile.frames();
        let mut output = Vec::new();
        let mut offset = 0;
        while offset < packet.frames() {
            if self.pending.is_empty() {
                self.first = packet.first_frame + offset as u64;
                self.qpc = packet
                    .qpc_100ns
                    .saturating_add(offset as u64 * 10_000_000 / u64::from(audio_wire::RATE));
                self.flags = packet.flags;
            } else {
                self.flags |= packet.flags & 4;
            } // Timestamp validity spans both inputs.
            let take = (frames - self.pending.len() / 2).min(packet.frames() - offset);
            self.pending.extend(
                packet.pcm[offset * 4..(offset + take) * 4]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes([b[0], b[1]])),
            );
            offset += take;
            if self.pending.len() == frames * 2 {
                let data = self
                    .opus
                    .as_mut()
                    .unwrap()
                    .encode_vec(&self.pending, audio_wire::MAX_OPUS_BYTES)?;
                output.push(Encoded {
                    generation,
                    first_frame: self.first,
                    qpc_100ns: self.qpc,
                    flags: self.flags,
                    frames: frames as u32,
                    data,
                });
                self.pending.clear();
            }
        }
        Ok(output)
    }
}

pub struct Decoder {
    profile: Profile,
    opus: Option<opus::Decoder>,
}
impl Decoder {
    pub fn new(profile: Profile) -> Result<Self> {
        Ok(Self {
            profile,
            opus: if profile == Profile::Pcm {
                None
            } else {
                Some(opus::Decoder::new(
                    audio_wire::RATE,
                    opus::Channels::Stereo,
                )?)
            },
        })
    }
    pub fn decode(&mut self, p: Encoded) -> Result<Packet> {
        let frames = p.frames as usize;
        ensure!(
            frames > 0 && frames <= audio_wire::MAX_PACKET_FRAMES,
            "Invalid decoded duration"
        );
        let pcm = if let Some(decoder) = self.opus.as_mut() {
            ensure!(
                frames == self.profile.frames()
                    && !p.data.is_empty()
                    && p.data.len() <= audio_wire::MAX_OPUS_BYTES,
                "Unexpected Opus packet size or duration"
            );
            ensure!(
                decoder.get_nb_samples(&p.data)? == frames,
                "Opus duration disagrees with header"
            );
            let mut samples = vec![0i16; frames * 2];
            ensure!(
                decoder.decode(&p.data, &mut samples, false)? == frames,
                "Decoded Opus duration differs"
            );
            samples.into_iter().flat_map(i16::to_le_bytes).collect()
        } else {
            ensure!(
                p.data.len() == frames * 4,
                "PCM duration disagrees with header"
            );
            p.data
        };
        Ok(Packet {
            first_frame: p.first_frame,
            qpc_100ns: p.qpc_100ns,
            flags: p.flags,
            pcm,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tone(first: usize, frames: usize) -> Packet {
        let pcm = (first..first + frames)
            .flat_map(|i| {
                let x =
                    (8000.0 * (i as f64 * 440.0 * std::f64::consts::TAU / 48000.0).sin()) as i16;
                [x, x].into_iter().flat_map(i16::to_le_bytes)
            })
            .collect();
        Packet {
            first_frame: first as u64,
            qpc_100ns: 100000 + first as u64 * 10000000 / 48000,
            flags: 0,
            pcm,
        }
    }
    #[test]
    fn arbitrary_capture_boundaries_preserve_audio_and_timestamps() {
        for profile in [Profile::Pcm, Profile::Opus5, Profile::Opus10] {
            let mut encoder = Encoder::new(profile).unwrap();
            let mut decoder = Decoder::new(profile).unwrap();
            let mut result = Vec::new();
            let mut position = 0;
            let mut bytes = 0;
            for size in [37, 503, 19, 881, 480, 2880] {
                for p in encoder.push(tone(position, size), 1).unwrap() {
                    assert_eq!(p.first_frame, result.len() as u64 / 4);
                    assert!(
                        p.qpc_100ns
                            .abs_diff(100000 + p.first_frame * 10000000 / 48000)
                            <= 1
                    );
                    bytes += p.data.len();
                    result.extend(decoder.decode(p).unwrap().pcm);
                }
                position += size;
            }
            assert_eq!(result.len(), 4800 * 4);
            if profile == Profile::Pcm {
                assert_eq!(result, tone(0, 4800).pcm);
            } else {
                assert_eq!(bytes, 1600); // 100 ms at 128 kbit/s, CBR.
                assert_eq!(encoder.lookahead, 120);
                let original = tone(0, 4800).pcm;
                let mut signal = 0f64;
                let mut error = 0f64;
                for i in 480..4500 {
                    let expected =
                        i16::from_le_bytes(original[i * 4..i * 4 + 2].try_into().unwrap()) as f64;
                    let at = (i + encoder.lookahead as usize) * 4;
                    let actual = i16::from_le_bytes(result[at..at + 2].try_into().unwrap()) as f64;
                    signal += expected * expected;
                    error += (actual - expected).powi(2);
                }
                assert!(
                    10.0 * (signal / error).log10() > 20.0,
                    "tone SNR after codec delay compensation"
                );
            }
        }
    }
    #[test]
    fn decoder_rejects_wrong_duration_and_pcm_length() {
        let mut e = Encoder::new(Profile::Opus10).unwrap();
        let mut packets = e.push(tone(0, 480), 1).unwrap();
        let mut p = packets.pop().unwrap();
        p.frames = 240;
        assert!(Decoder::new(Profile::Opus5).unwrap().decode(p).is_err());
        let p = Encoded {
            generation: 1,
            first_frame: 0,
            qpc_100ns: 0,
            flags: 0,
            frames: 480,
            data: vec![0; 4],
        };
        assert!(Decoder::new(Profile::Pcm).unwrap().decode(p).is_err());
    }
}
