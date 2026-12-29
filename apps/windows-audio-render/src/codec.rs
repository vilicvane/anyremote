//! One low-delay codec state per authorized APP audio generation.
use crate::split_capture;
use anyhow::{Context, Result, ensure};
use anyremote_session::audio::{
    AudioPacket, AudioProfile, FRAME_BYTES, OPUS_BYTES, OPUS_FRAMES, PcmHeader, SAMPLE_RATE,
};
use anyremote_windows_audio::Packet;
use std::time::Instant;

/// Capture-thread encoder scoped to a single authorized attachment and generation.
pub struct AppEncoder {
    attachment: u64,
    generation: u64,
    sequence: u64,
    opus: Option<OpusEncoder>,
}
struct OpusEncoder {
    codec: opus::Encoder,
    samples: Vec<i16>,
    first: Option<(Instant, PcmHeader)>,
    next_position: Option<u64>,
}
impl AppEncoder {
    /// Create empty codec history for the profile selected during admission.
    pub fn new(attachment: u64, generation: u64, profile: AudioProfile) -> Result<Self> {
        ensure!(
            attachment != 0 && generation != 0,
            "invalid APP audio identity"
        );
        let opus = if profile == AudioProfile::Opus10 {
            let mut codec = opus::Encoder::new(
                SAMPLE_RATE,
                opus::Channels::Stereo,
                opus::Application::LowDelay,
            )?;
            codec.set_bitrate(opus::Bitrate::Bits(192_000))?;
            codec.set_vbr(false)?;
            Some(OpusEncoder {
                codec,
                samples: Vec::with_capacity(OPUS_FRAMES as usize * 2),
                first: None,
                next_position: None,
            })
        } else {
            None
        };
        Ok(Self {
            attachment,
            generation,
            sequence: 1,
            opus,
        })
    }
    /// Assemble at most one unfinished 10 ms frame. A discontinuity drops its
    /// unfinished prefix rather than combining samples from different times.
    pub fn encode(
        &mut self,
        packet: &Packet,
        captured: Instant,
    ) -> Result<Vec<(Instant, AudioPacket)>> {
        let Some(opus) = &mut self.opus else {
            return Ok(split_capture(
                self.attachment,
                self.generation,
                &mut self.sequence,
                packet,
            )?
            .into_iter()
            .map(|p| (captured, AudioPacket::Pcm(p)))
            .collect());
        };
        ensure!(
            (1..=SAMPLE_RATE).contains(&packet.frames)
                && packet.pcm.len() == packet.frames as usize * FRAME_BYTES,
            "invalid native audio extent"
        );
        ensure!(
            !packet.silent || packet.pcm.iter().all(|v| *v == 0),
            "nonzero silent input"
        );
        let mut discontinuity = packet.discontinuity
            || opus
                .next_position
                .is_some_and(|p| packet.device_position != 0 && p != packet.device_position);
        if discontinuity {
            opus.samples.clear();
            opus.first = None;
            opus.codec.reset_state()?;
        }
        opus.next_position = if packet.device_position != 0 {
            Some(
                packet
                    .device_position
                    .checked_add(u64::from(packet.frames))
                    .context("audio position overflow")?,
            )
        } else {
            None
        };
        let mut offset = 0usize;
        let mut out = Vec::new();
        while offset < packet.frames as usize {
            if let Some((_, header)) = &mut opus.first {
                header.timestamp_valid &= packet.timestamp_valid;
                header.silent &= packet.silent;
            } else {
                let qpc_100ns = if packet.timestamp_valid {
                    packet
                        .qpc_100ns
                        .checked_add(offset as u64 * 10_000_000 / u64::from(SAMPLE_RATE))
                        .context("audio timestamp overflow")?
                } else {
                    packet.qpc_100ns
                };
                opus.first = Some((
                    captured,
                    PcmHeader {
                        attachment: self.attachment,
                        generation: self.generation,
                        sequence: self.sequence,
                        frames: OPUS_FRAMES,
                        device_position: packet.device_position + offset as u64,
                        qpc_100ns,
                        timestamp_valid: packet.timestamp_valid,
                        discontinuity,
                        silent: packet.silent,
                    },
                ));
            }
            let count = (OPUS_FRAMES as usize - opus.samples.len() / 2)
                .min(packet.frames as usize - offset);
            let samples = &packet.pcm[offset * FRAME_BYTES..(offset + count) * FRAME_BYTES];
            opus.samples.extend(
                samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b)),
            );
            offset += count;
            if opus.samples.len() == OPUS_FRAMES as usize * 2 {
                let payload = opus.codec.encode_vec(&opus.samples, OPUS_BYTES)?;
                ensure!(
                    payload.len() == OPUS_BYTES,
                    "unexpected Opus CBR payload length"
                );
                let (at, header) = opus
                    .first
                    .take()
                    .expect("full samples have a source header");
                out.push((at, AudioPacket::Opus { header, payload }));
                self.sequence = self
                    .sequence
                    .checked_add(1)
                    .context("audio sequence exhausted")?;
                opus.samples.clear();
                discontinuity = false;
            }
        }
        Ok(out)
    }
}

/// Maximum consecutive lost 10 ms Opus packets concealed via libopus PLC
/// before treating the gap as a full blackout and resetting decoder state.
const MAX_PLC_PACKETS: u64 = 5;
/// 2 ms linear fade-in (96 stereo frames at 48 kHz) applied after a decoder
/// state reset to eliminate boundary clicks.
const RESET_FADE_IN_FRAMES: usize = 96;

/// In-order playback state for one authenticated, negotiated APP audio stream.
pub struct AppDecoder {
    attachment: u64,
    generation: u64,
    last: u64,
    plc_frames: u64,
    gap_resets: u64,
    opus: Option<opus::Decoder>,
}
impl AppDecoder {
    /// Bind an empty decoder to the exact grant selected by both peers.
    pub fn new(attachment: u64, generation: u64, profile: AudioProfile) -> Result<Self> {
        ensure!(
            attachment != 0 && generation != 0,
            "invalid APP audio identity"
        );
        Ok(Self {
            attachment,
            generation,
            last: 0,
            plc_frames: 0,
            gap_resets: 0,
            opus: if profile == AudioProfile::Opus10 {
                Some(opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)?)
            } else {
                None
            },
        })
    }
    /// The last successfully decoded packet, or zero before any playback.
    pub fn sequence(&self) -> u64 {
        self.last
    }
    /// Number of 10 ms frames synthesized via Opus PLC for lost packets.
    pub fn plc_frames(&self) -> u64 {
        self.plc_frames
    }
    /// Number of decoder state resets caused by gaps exceeding the PLC window.
    pub fn gap_resets(&self) -> u64 {
        self.gap_resets
    }
    /// Skip late packets and stale identities before touching the decoder.
    /// Gaps reset prediction and go straight to the latest sound; no PLC queue.
    pub fn decode(&mut self, packet: AudioPacket) -> Result<Option<Vec<u8>>> {
        let header = packet.header();
        if (header.attachment, header.generation) != (self.attachment, self.generation)
            || header.sequence <= self.last
        {
            return Ok(None);
        }
        let sequence = header.sequence;
        let pcm = match (packet, &mut self.opus) {
            (AudioPacket::Pcm(frame), None) => {
                frame.validate()?;
                frame.pcm
            }
            (AudioPacket::Opus { header, payload }, Some(decoder)) => {
                header.validate()?;
                ensure!(
                    header.frames == OPUS_FRAMES
                        && payload.len() == OPUS_BYTES
                        && opus::packet::get_nb_frames(&payload)? == 1
                        && decoder.get_nb_samples(&payload)? == OPUS_FRAMES as usize,
                    "invalid negotiated Opus packet"
                );
                let mut pcm = Vec::with_capacity(OPUS_FRAMES as usize * FRAME_BYTES);
                let mut fade_in_reset = false;
                if header.discontinuity {
                    decoder.reset_state()?;
                    fade_in_reset = self.last > 0;
                } else if self.last > 0 && self.last.checked_add(1) != Some(sequence) {
                    let gap = sequence.saturating_sub(self.last).saturating_sub(1);
                    if (1..=MAX_PLC_PACKETS).contains(&gap) {
                        // Use Opus PLC across 1–5 lost 10 ms packets (up to 50 ms)
                        // so Wi-Fi congestion bursts fade smoothly without clicks
                        // and without draining 30–50 ms out of the render buffer.
                        let mut plc = [0i16; OPUS_FRAMES as usize * 2];
                        for _ in 0..gap {
                            ensure!(
                                decoder.decode(&[], &mut plc, false)? == OPUS_FRAMES as usize,
                                "unexpected Opus PLC duration"
                            );
                            self.plc_frames = self.plc_frames.saturating_add(1);
                            pcm.extend(plc.into_iter().flat_map(i16::to_le_bytes));
                        }
                    } else {
                        decoder.reset_state()?;
                        self.gap_resets = self.gap_resets.saturating_add(1);
                        fade_in_reset = true;
                    }
                }
                let mut samples = [0i16; OPUS_FRAMES as usize * 2];
                ensure!(
                    decoder.decode(&payload, &mut samples, false)? == OPUS_FRAMES as usize,
                    "unexpected Opus decode duration"
                );
                if header.silent {
                    samples.fill(0);
                } else if fade_in_reset {
                    for frame in 0..RESET_FADE_IN_FRAMES.min(OPUS_FRAMES as usize) {
                        let gain = frame as f64 / RESET_FADE_IN_FRAMES as f64;
                        let idx = frame * 2;
                        samples[idx] = (f64::from(samples[idx]) * gain).round() as i16;
                        samples[idx + 1] = (f64::from(samples[idx + 1]) * gain).round() as i16;
                    }
                }
                pcm.extend(samples.into_iter().flat_map(i16::to_le_bytes));
                pcm
            }
            _ => anyhow::bail!("unexpected APP audio profile"),
        };
        self.last = sequence;
        Ok(Some(pcm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample(position: u64) -> i16 {
        (8000. * (position as f64 * 440. * std::f64::consts::TAU / 48000.).sin()) as i16
    }
    fn packet(position: u64, n: u32) -> Packet {
        Packet {
            device_position: position,
            qpc_100ns: 10_000 + position * 10_000_000 / 48_000,
            timestamp_valid: true,
            frames: n,
            silent: false,
            discontinuity: false,
            pcm: (position..position + u64::from(n))
                .flat_map(|i| {
                    [sample(i), sample(i)]
                        .into_iter()
                        .flat_map(i16::to_le_bytes)
                })
                .collect(),
        }
    }
    #[test]
    fn opus10_uses_first_sample_clock_for_split_captures_and_recovers_the_tone() {
        let mut enc = AppEncoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let mut dec = AppDecoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let first = Instant::now();
        let mut at = first;
        let mut position = 0;
        let mut result = Vec::new();
        for n in [37, 503, 19, 881, 480, 2880] {
            for (stamp, frame) in enc.encode(&packet(position, n), at).unwrap() {
                let AudioPacket::Opus { header, payload } = &frame else {
                    panic!("expected negotiated Opus")
                };
                assert_eq!(payload.len(), OPUS_BYTES);
                assert_eq!(header.device_position, result.len() as u64 / 4);
                assert!(
                    header
                        .qpc_100ns
                        .abs_diff(10_000 + header.device_position * 10_000_000 / 48_000)
                        <= 1
                );
                if header.sequence == 1 {
                    assert_eq!(stamp, first);
                }
                result.extend(dec.decode(frame).unwrap().unwrap());
            }
            at += Duration::from_millis(1);
            position += u64::from(n);
        }
        assert_eq!(dec.sequence(), 10);
        assert_eq!(result.len(), 4800 * 4);
        // LowDelay at 48 kHz adds 120 frames of algorithmic lookahead.
        let (mut wanted, mut error) = (0., 0.);
        for i in 480..4400 {
            let ideal = f64::from(sample(i));
            let index = (i as usize + 120) * 4;
            let actual = f64::from(i16::from_le_bytes(
                result[index..index + 2].try_into().unwrap(),
            ));
            wanted += ideal * ideal;
            error += (actual - ideal).powi(2);
        }
        assert!(10. * (wanted / error).log10() > 20.);
    }
    #[test]
    fn gaps_stale_generations_profile_and_toc_do_not_feed_previous_audio() {
        let now = Instant::now();
        let mut enc = AppEncoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let mut dec = AppDecoder::new(3, 7, AudioProfile::Opus10).unwrap();
        assert!(enc.encode(&packet(0, 230), now).unwrap().is_empty());
        let mut p = packet(1000, 960);
        p.discontinuity = true;
        p.silent = true;
        p.pcm.fill(0);
        let frames = enc.encode(&p, now).unwrap();
        let current = frames[0].1.clone();
        assert_eq!(current.header().device_position, 1000);
        assert!(current.header().discontinuity);
        let mut retired = current.clone();
        let AudioPacket::Opus { header, .. } = &mut retired else {
            unreachable!()
        };
        header.generation = 6;
        assert!(dec.decode(retired).unwrap().is_none());
        let mut malformed = current.clone();
        let AudioPacket::Opus { payload, .. } = &mut malformed else {
            unreachable!()
        };
        payload[0] = 3 << 3; // SILK 60 ms disagrees with the negotiated 10 ms.
        assert!(dec.decode(malformed).is_err());
        assert_eq!(dec.sequence(), 0);
        let mut seq = 1;
        let pcm = split_capture(3, 7, &mut seq, &p).unwrap().remove(0);
        assert!(dec.decode(AudioPacket::Pcm(pcm)).is_err());
        let latest = dec.decode(frames[1].1.clone()).unwrap().unwrap();
        assert_eq!(latest, vec![0; OPUS_FRAMES as usize * 4]);
        assert!(dec.decode(current).unwrap().is_none());
        assert_eq!(dec.sequence(), 2);
    }

    #[test]
    fn opus10_with_zero_device_position_keeps_continuous_codec_state() {
        // Windows VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK reports device_position=0
        // on every packet; consecutive packets must never trigger encoder/decoder resets.
        let mut enc = AppEncoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let mut dec = AppDecoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let now = Instant::now();
        let mut result = Vec::new();
        for idx in 0..10u64 {
            let mut pkt = packet(idx * 480, 480);
            pkt.device_position = 0;
            let frames = enc.encode(&pkt, now).unwrap();
            assert_eq!(frames.len(), 1);
            assert!(
                !frames[0].1.header().discontinuity,
                "packet {idx} must not be marked discontinuous"
            );
            result.extend(dec.decode(frames[0].1.clone()).unwrap().unwrap());
        }
        assert_eq!(dec.sequence(), 10);
        let (mut wanted, mut error) = (0., 0.);
        for i in 480..4400 {
            let ideal = f64::from(sample(i));
            let index = (i as usize + 120) * 4;
            let actual = f64::from(i16::from_le_bytes(
                result[index..index + 2].try_into().unwrap(),
            ));
            wanted += ideal * ideal;
            error += (actual - ideal).powi(2);
        }
        assert!(10. * (wanted / error).log10() > 20.);
    }

    #[test]
    fn isolated_opus_packet_loss_uses_plc_without_resetting_decoder() {
        let mut enc = AppEncoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let mut dec = AppDecoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let now = Instant::now();
        let mut encoded = Vec::new();
        for idx in 0..8u64 {
            let mut pkt = packet(idx * 480, 480);
            pkt.device_position = 0;
            encoded.extend(enc.encode(&pkt, now).unwrap().into_iter().map(|(_, p)| p));
        }
        // Drop packet index 4 (sequence 5), simulating a single 10 ms Wi-Fi loss.
        let mut total_bytes = 0usize;
        for (idx, frame) in encoded.into_iter().enumerate() {
            if idx == 4 {
                continue;
            }
            let pcm = dec.decode(frame).unwrap().unwrap();
            if idx == 5 {
                // Emits 1 concealed PLC frame + arriving frame (2 x 10 ms).
                assert_eq!(pcm.len(), OPUS_FRAMES as usize * FRAME_BYTES * 2);
                // Concealed audio should remain non-zero rather than hard-muting to silence.
                assert!(
                    pcm[..OPUS_FRAMES as usize * FRAME_BYTES]
                        .iter()
                        .any(|&b| b != 0)
                );
            } else {
                assert_eq!(pcm.len(), OPUS_FRAMES as usize * FRAME_BYTES);
            }
            total_bytes += pcm.len();
        }
        assert_eq!(total_bytes, 8 * OPUS_FRAMES as usize * FRAME_BYTES);
        assert_eq!(dec.sequence(), 8);
        assert_eq!(dec.plc_frames(), 1);
        assert_eq!(dec.gap_resets(), 0);
    }

    #[test]
    fn burst_opus_loss_uses_plc_up_to_five_packets_and_long_gap_fades_in() {
        let mut enc = AppEncoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let mut dec = AppDecoder::new(3, 7, AudioProfile::Opus10).unwrap();
        let now = Instant::now();
        let mut encoded = Vec::new();
        for idx in 0..20u64 {
            let mut pkt = packet(idx * 480, 480);
            pkt.device_position = 0;
            encoded.extend(enc.encode(&pkt, now).unwrap().into_iter().map(|(_, p)| p));
        }

        // Feed packets 0..3, drop 4..7 (4-packet burst -> concealed with 4 PLC frames).
        for frame in &encoded[0..4] {
            assert!(dec.decode(frame.clone()).unwrap().is_some());
        }
        let resumed = dec.decode(encoded[8].clone()).unwrap().unwrap();
        assert_eq!(resumed.len(), OPUS_FRAMES as usize * FRAME_BYTES * 5);
        assert_eq!(dec.plc_frames(), 4);
        assert_eq!(dec.gap_resets(), 0);

        // Drop packets 9..16 (8-packet blackout > 5 -> resets cleanly with fade-in).
        let blackout_resume = dec.decode(encoded[17].clone()).unwrap().unwrap();
        assert_eq!(blackout_resume.len(), OPUS_FRAMES as usize * FRAME_BYTES);
        assert_eq!(dec.gap_resets(), 1);
        assert_eq!(
            i16::from_le_bytes([blackout_resume[0], blackout_resume[1]]),
            0
        );
    }
}
