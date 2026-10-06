//! A connection owns one H.264 reference chain for its main window. Auxiliary
//! surfaces remain independent lossless blocks. Coalesce images BEFORE encoding.
use crate::gpu_video::{EncoderInput, Pixels};
use crate::video_alpha::{Alpha, MAX_TILES, TILE_BYTES};
use crate::{
    frame_codec,
    frame_limits::MAX_FRAME_BYTES,
    video_codec::{self, Decoder, Encoder},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{Cursor, Read, Write},
    time::Instant,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Lz4,
    H264,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub max_fps: u16,
    pub mode: Mode,
    pub bitrate: u32,
    pub software: bool,
    pub qp: u8,
    pub max_in_flight: u8,
    pub adaptive_in_flight: bool,
    pub diagnostic_pixels: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            max_fps: crate::frame_pacing::DEFAULT_MAX_FPS,
            mode: Mode::Lz4,
            bitrate: 12_000_000,
            software: false,
            qp: 18,
            max_in_flight: 0,
            adaptive_in_flight: false,
            diagnostic_pixels: false,
        }
    }
}
impl Config {
    pub fn validate(self) -> Result<()> {
        crate::frame_pacing::interval_100ns(self.max_fps)?;
        ensure!(self.max_in_flight <= 16, "Invalid decoded frame window");
        ensure!(
            !self.adaptive_in_flight || self.max_in_flight > 0,
            "Adaptive frame window needs a finite base"
        );
        ensure!(
            self.qp == 0 || (16..=51).contains(&self.qp),
            "Invalid H.264 quality"
        );
        ensure!(
            (100_000..=100_000_000).contains(&self.bitrate),
            "Video bitrate out of bounds"
        );
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub geometry: u64,
    pub timestamp: i64,
    pub main: bool,
}
impl Image {
    fn key(self) -> (u32, u32, u64) {
        (self.width, self.height, self.geometry)
    }
    fn bytes(self) -> Result<usize> {
        let n = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|n| n.checked_mul(4))
            .context("Image overflow")?;
        ensure!(n <= MAX_FRAME_BYTES, "Image exceeds bound");
        Ok(n)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    qp: u8,
    generation: u64,
    index: u64,
    geometry: u64,
    size: [u32; 2],
    bitrate: u32,
    backend: String,
    time: i64,
    alpha_bytes: u32,
    alpha_layout: u8,
    alpha_raw_bytes: u32,
    encode_us: u64,
    source_center_bgra: Option<[u8; 4]>,
}
#[derive(Debug, Clone, Serialize, Default)]
pub struct Stats {
    pub qp: u8,
    pub codec: String,
    pub backend: String,
    pub decoder_backend: String,
    pub decoder_fallback: Option<String>,
    pub target_bitrate: u32,
    pub raw_bytes: usize,
    pub wire_bytes: usize,
    pub encode_us: u64,
    pub decode_us: u64,
    pub generation: u64,
    pub index: u64,
    pub alpha_bytes: usize,
    pub alpha_layout: u8,
    pub alpha_raw_bytes: usize,
    pub compressed: bool,
    pub fallback: Option<String>,
    pub source_center_bgra: Option<[u8; 4]>,
}
pub struct Writer {
    config: Config,
    encoder: Option<Encoder>,
    gpu_input: Option<EncoderInput>,
    key: Option<(u32, u32, u64)>,
    failed: Option<String>,
    generation: u64,
    index: u64,
}
impl Writer {
    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            encoder: None,
            gpu_input: None,
            key: None,
            failed: None,
            generation: 0,
            index: 0,
        })
    }
    pub fn write(
        &mut self,
        out: &mut impl Write,
        image: Image,
        pixels: &[u8],
        compress: bool,
    ) -> Result<Stats> {
        self.write_pixels(out, image, &Pixels::Cpu(pixels.to_vec()), compress)
    }
    pub fn write_pixels(
        &mut self,
        out: &mut impl Write,
        image: Image,
        pixels: &Pixels,
        compress: bool,
    ) -> Result<Stats> {
        ensure!(pixels.len() == image.bytes()?, "Image byte count differs");
        if !image.main || pixels.is_empty() || self.config.mode == Mode::Lz4 || !compress {
            if image.main && !pixels.is_empty() {
                self.encoder = None;
                self.key = None;
            }
            return self.lossless(out, &pixels.read()?, compress);
        }
        if self.key != Some(image.key()) {
            self.encoder = None;
            self.gpu_input = None;
            self.failed = None;
            self.key = Some(image.key());
            self.index = 0;
            self.generation = self
                .generation
                .checked_add(1)
                .context("Video generation exhausted")?;
            match video_codec::coded_size(image.width, image.height).and_then(|s| {
                if !self.config.software
                    && let Pixels::Gpu(gpu) = pixels
                {
                    match (|| -> Result<Encoder> {
                        let device = gpu.device.clone();
                        let prepare = EncoderInput::new(device.clone(), s)?;
                        let encoder =
                            Encoder::with_gpu(s, self.config.bitrate, self.config.qp, device)?;
                        self.gpu_input = Some(prepare);
                        Ok(encoder)
                    })() {
                        Ok(e) => return Ok(e),
                        Err(e) => self.failed = Some(format!("GPU input: {e:#}")),
                    }
                }
                Encoder::with_quality(
                    s,
                    self.config.bitrate,
                    !self.config.software,
                    self.config.qp,
                )
            }) {
                Ok(e) => self.encoder = Some(e),
                Err(e) => self.failed = Some(format!("{e:#}")),
            }
        }
        if self.encoder.is_none() {
            return self.lossless(out, &pixels.read()?, compress);
        }
        let result = (|| -> Result<(Vec<u8>, Header)> {
            // Explicit pixel-oracle mode only; normal streaming never reads
            // color pixels back to the CPU.
            let source_center_bgra = if self.config.diagnostic_pixels {
                Some(
                    pixels
                        .region(
                            [image.width, image.height],
                            [image.width / 2, image.height / 2],
                            [1, 1],
                        )?
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("Invalid diagnostic pixel"))?,
                )
            } else {
                None
            };
            let began = Instant::now();
            let enc = self.encoder.as_mut().unwrap();
            let (coded, alpha) =
                if let (Some(prepare), Pixels::Gpu(gpu)) = (&self.gpu_input, pixels) {
                    let (nv12, alpha) = prepare.prepare(gpu)?;
                    (enc.encode_gpu(&nv12, image.timestamp)?, alpha)
                } else {
                    let cpu = pixels.read()?;
                    let nv12 = video_codec::to_nv12(&cpu, image.width, image.height, enc.size)?;
                    (
                        enc.encode(&nv12, image.timestamp)?,
                        Alpha::Full(cpu.as_chunks::<4>().0.iter().map(|p| p[3]).collect()),
                    )
                };
            let (alpha_layout, alpha_raw_bytes, alpha) =
                alpha.encode([image.width, image.height])?;
            self.index = self
                .index
                .checked_add(1)
                .context("Video sequence exhausted")?;
            let header = Header {
                qp: enc.qp,
                generation: self.generation,
                index: self.index,
                geometry: image.geometry,
                size: enc.size,
                bitrate: enc.bitrate,
                backend: enc.backend.clone(),
                time: image.timestamp,
                alpha_bytes: alpha.len() as u32,
                alpha_layout,
                alpha_raw_bytes,
                encode_us: began.elapsed().as_micros() as u64,
                source_center_bgra,
            };
            let meta = serde_json::to_vec(&header)?;
            ensure!(meta.len() <= 2048, "Video header too large");
            let mut payload = Vec::with_capacity(4 + meta.len() + coded.len() + alpha.len());
            payload.extend((meta.len() as u32).to_le_bytes());
            payload.extend(meta);
            payload.extend(coded);
            payload.extend(alpha);
            Ok((payload, header))
        })();
        let (payload, h) = match result {
            Ok(v) => v,
            Err(e) => {
                self.failed = Some(format!("H.264 stopped: {e:#}"));
                let hardware = self
                    .encoder
                    .as_ref()
                    .is_some_and(|e| e.backend.starts_with("hardware:"));
                self.encoder = None;
                self.gpu_input = None;
                // A hardware failure may occur after successful negotiation.
                // Restart from an IDR in software before falling back to LZ4.
                if hardware
                    && let Ok(enc) =
                        video_codec::coded_size(image.width, image.height).and_then(|size| {
                            Encoder::with_quality(size, self.config.bitrate, false, self.config.qp)
                        })
                {
                    self.encoder = Some(enc);
                    self.generation = self
                        .generation
                        .checked_add(1)
                        .context("Video generation exhausted")?;
                    self.index = 0;
                    return self.write_pixels(out, image, pixels, compress);
                }
                return self.lossless(out, &pixels.read()?, compress);
            }
        };
        out.write_all(&[2])?;
        out.write_all(&(payload.len() as u32).to_le_bytes())?;
        out.write_all(&payload)?;
        Ok(Stats {
            codec: "h264".into(),
            qp: h.qp,
            backend: h.backend,
            target_bitrate: h.bitrate,
            raw_bytes: pixels.len(),
            wire_bytes: payload.len() + 5,
            encode_us: h.encode_us,
            generation: h.generation,
            index: h.index,
            alpha_bytes: h.alpha_bytes as usize,
            alpha_layout: h.alpha_layout,
            alpha_raw_bytes: h.alpha_raw_bytes as usize,
            source_center_bgra: h.source_center_bgra,
            compressed: true,
            fallback: self.failed.clone(),
            ..Default::default()
        })
    }
    fn lossless(&self, out: &mut impl Write, pixels: &[u8], compress: bool) -> Result<Stats> {
        let s = frame_codec::write(out, pixels, compress)?;
        Ok(Stats {
            codec: if s.compressed { "lz4" } else { "bgra" }.into(),
            backend: "lossless".into(),
            raw_bytes: s.raw_bytes,
            wire_bytes: s.wire_bytes,
            encode_us: s.encode_us,
            compressed: s.compressed,
            fallback: self.failed.clone(),
            ..Default::default()
        })
    }
}

#[derive(Default)]
pub struct Reader {
    decoder: Option<Decoder>,
    header: Option<Header>,
    last_generation: u64,
    software_decode: bool,
}
impl Reader {
    pub fn with_hardware(hardware: bool) -> Self {
        Self {
            software_decode: !hardware,
            ..Self::default()
        }
    }
    pub fn read(&mut self, input: &mut impl Read, image: Image) -> Result<(Vec<u8>, Stats)> {
        let (pixels, stats) = self.read_pixels(input, image)?;
        Ok((pixels.read()?.into_owned(), stats))
    }
    pub fn read_pixels(&mut self, input: &mut impl Read, image: Image) -> Result<(Pixels, Stats)> {
        let expected = image.bytes()?;
        let mut prefix = [0; 5];
        input.read_exact(&mut prefix)?;
        let length = u32::from_le_bytes(prefix[1..].try_into().unwrap()) as usize;
        if prefix[0] < 2 {
            let mut chained = Cursor::new(prefix).chain(input);
            let (pixels, decode_us) = frame_codec::read_timed(&mut chained, expected)?;
            if image.main && !pixels.is_empty() {
                self.decoder = None;
                self.header = None;
            }
            return Ok((
                Pixels::Cpu(pixels),
                Stats {
                    codec: if prefix[0] == 1 { "lz4" } else { "bgra" }.into(),
                    backend: "lossless".into(),
                    raw_bytes: expected,
                    wire_bytes: 5 + length,
                    decode_us,
                    compressed: prefix[0] == 1,
                    ..Default::default()
                },
            ));
        }
        ensure!(
            prefix[0] == 2 && image.main && expected > 0,
            "Unexpected video codec/surface"
        );
        // The encoded alpha block can be a little larger than its source bytes.
        let alpha_limit = lz4_flex::block::get_maximum_output_size(
            (expected / 4).max(MAX_TILES * (TILE_BYTES + 4)),
        );
        ensure!(
            (5..=video_codec::MAX_PACKET_BYTES + alpha_limit + 2052).contains(&length),
            "Video payload exceeds bounds"
        );
        let mut n = [0; 4];
        input.read_exact(&mut n)?;
        let n = u32::from_le_bytes(n) as usize;
        ensure!(
            (1..=2048).contains(&n) && n + 4 < length,
            "Invalid video header length"
        );
        let mut meta = vec![0; n];
        input.read_exact(&mut meta)?;
        let h: Header = serde_json::from_slice(&meta)?;
        ensure!(
            h.generation > 0
                && h.index > 0
                && h.geometry == image.geometry
                && h.time == image.timestamp,
            "Video identity mismatch"
        );
        ensure!(
            h.size == video_codec::coded_size(image.width, image.height)?
                && (h.qp == 0 || (16..=51).contains(&h.qp))
                && h.backend.len() <= 256
                && (100_000..=100_000_000).contains(&h.bitrate),
            "Invalid video format"
        );
        let alpha_len = h.alpha_bytes as usize;
        ensure!(
            alpha_len <= alpha_limit && alpha_len < length - 4 - n,
            "Invalid alpha length"
        );
        let coded_len = length - 4 - n - alpha_len;
        ensure!(
            coded_len <= video_codec::MAX_PACKET_BYTES,
            "H.264 access unit exceeds bound"
        );
        let new = self
            .header
            .as_ref()
            .is_none_or(|old| old.generation != h.generation);
        if new {
            ensure!(
                h.generation > self.last_generation && h.index == 1,
                "Video generation replay or missing keyframe"
            );
        } else {
            let old = self.header.as_ref().unwrap();
            ensure!(
                old.index.checked_add(1) == Some(h.index)
                    && old.size == h.size
                    && old.geometry == h.geometry
                    && old.backend == h.backend
                    && old.bitrate == h.bitrate
                    && old.qp == h.qp
                    && h.time >= old.time,
                "Video reference chain or format changed"
            );
        }
        let mut encoded = vec![0; coded_len];
        input.read_exact(&mut encoded)?;
        let mut encoded_alpha = vec![0; alpha_len];
        input.read_exact(&mut encoded_alpha)?;
        let began = Instant::now();
        let alpha = Alpha::decode(
            h.alpha_layout,
            h.alpha_raw_bytes,
            &encoded_alpha,
            [image.width, image.height],
        )?;
        if new {
            let n = video_codec::nal_types(&encoded);
            ensure!(
                n.contains(&5) && n.contains(&7) && n.contains(&8),
                "New video stream lacks IDR/SPS/PPS"
            );
            self.decoder = Some(Decoder::with_hardware(h.size, !self.software_decode)?);
            self.last_generation = h.generation;
        }
        let pixels = self
            .decoder
            .as_mut()
            .context("Missing H.264 decoder")?
            .decode_image(&encoded, h.time, [image.width, image.height], &alpha)?;
        let stats = Stats {
            codec: "h264".into(),
            qp: h.qp,
            backend: h.backend.clone(),
            decoder_backend: self.decoder.as_ref().unwrap().backend.clone(),
            decoder_fallback: self.decoder.as_ref().unwrap().fallback.clone(),
            target_bitrate: h.bitrate,
            raw_bytes: expected,
            wire_bytes: length + 5,
            encode_us: h.encode_us,
            decode_us: began.elapsed().as_micros() as u64,
            generation: h.generation,
            index: h.index,
            alpha_bytes: alpha_len,
            alpha_layout: h.alpha_layout,
            alpha_raw_bytes: h.alpha_raw_bytes as usize,
            source_center_bgra: h.source_center_bgra,
            compressed: true,
            fallback: None,
        };
        self.header = Some(h);
        Ok((pixels, stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            mode: Mode::H264,
            software: true,
            ..Default::default()
        }
    }
    fn image(width: u32, height: u32, geometry: u64, timestamp: i64) -> Image {
        Image {
            width,
            height,
            geometry,
            timestamp,
            main: true,
        }
    }
    fn pixels(image: Image, shade: u8) -> Vec<u8> {
        (0..image.width * image.height)
            .flat_map(|i| {
                let alpha = if i % image.width < 4 { 64 } else { 255 };
                let value = (u32::from(shade) * u32::from(alpha) / 255) as u8;
                [value, value, value, alpha]
            })
            .collect()
    }
    fn packet(writer: &mut Writer, image: Image, shade: u8) -> Vec<u8> {
        let mut wire = vec![];
        let s = writer
            .write(&mut wire, image, &pixels(image, shade), true)
            .unwrap();
        assert_eq!(s.codec, "h264", "Unexpected fallback: {:?}", s.fallback);
        assert_eq!(s.wire_bytes, wire.len());
        wire
    }
    fn receive(reader: &mut Reader, wire: &[u8], image: Image, shade: u8) -> Stats {
        let mut input = wire;
        let (decoded, stats) = reader.read(&mut input, image).unwrap();
        assert!(input.is_empty());
        let expected = pixels(image, shade);
        assert_eq!(decoded.len(), expected.len());
        for (a, b) in decoded
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<4>().0)
        {
            assert_eq!(a[3], b[3], "Alpha must remain exact");
            for c in 0..3 {
                assert!(
                    a[c].abs_diff(b[c]) <= 6,
                    "Color or frame mismatch: {a:?} != {b:?}"
                );
            }
        }
        stats
    }

    #[test]
    fn immediate_frames_survive_auxiliary_interleaving_resize_and_reconnect() {
        let mut writer = Writer::new(config()).unwrap();
        let mut reader = Reader::default();
        for (index, (w, h, g)) in [
            (65, 49, 1),
            (65, 49, 1),
            (97, 81, 2),
            (65, 49, 3),
            (65, 49, 3),
        ]
        .into_iter()
        .enumerate()
        {
            let image = image(w, h, g, index as i64 * 333333);
            let shade = 40 + index as u8 * 35;
            let wire = packet(&mut writer, image, shade);
            let s = receive(&mut reader, &wire, image, shade);
            if index == 0 || (2..=3).contains(&index) {
                assert_eq!(s.index, 1);
            }
            let aux = Image {
                main: false,
                ..image
            };
            let source = pixels(aux, 255);
            let mut wire = vec![];
            writer.write(&mut wire, aux, &source, true).unwrap();
            assert_eq!(reader.read(&mut &wire[..], aux).unwrap().0, source);
        }
        // A new connection has its own decoder reference chain and first IDR.
        let mut writer = Writer::new(config()).unwrap();
        let image = image(65, 49, 1, 0);
        let wire = packet(&mut writer, image, 120);
        assert_eq!(
            receive(&mut Reader::default(), &wire, image, 120).generation,
            1
        );
        let mut reader = Reader::default();
        receive(&mut reader, &wire, image, 120);
        let mut raw = vec![];
        writer
            .write(&mut raw, image, &pixels(image, 140), false)
            .unwrap();
        receive(&mut reader, &raw, image, 140);
        let resumed = packet(&mut writer, image, 160);
        let stats = receive(&mut reader, &resumed, image, 160);
        assert_eq!((stats.generation, stats.index), (2, 1));
    }

    #[test]
    fn software_decoder_override_survives_stream_recreation() {
        let mut writer = Writer::new(config()).unwrap();
        let mut reader = Reader::with_hardware(false);
        for (index, width) in [65, 97, 65].into_iter().enumerate() {
            let image = image(width, 49, index as u64 + 1, index as i64 * 333333);
            let wire = packet(&mut writer, image, 120);
            let stats = receive(&mut reader, &wire, image, 120);
            assert_eq!(stats.decoder_backend, "software: Microsoft H.264");
            assert!(stats.decoder_fallback.is_none());
            assert_eq!(stats.index, 1);
        }
    }

    #[test]
    fn reference_chain_rejects_missing_replayed_and_wrong_geometry_frames() {
        let mut writer = Writer::new(config()).unwrap();
        let first = image(64, 64, 1, 0);
        let second = image(64, 64, 1, 333333);
        let third = image(64, 64, 1, 666666);
        let p1 = packet(&mut writer, first, 50);
        let p2 = packet(&mut writer, second, 90);
        let p3 = packet(&mut writer, third, 130);
        assert!(Reader::default().read(&mut &p2[..], second).is_err());
        let mut reader = Reader::default();
        receive(&mut reader, &p1, first, 50);
        assert!(reader.read(&mut &p3[..], third).is_err());
        receive(&mut reader, &p2, second, 90);
        assert!(reader.read(&mut &p2[..], second).is_err());
        assert!(
            reader
                .read(
                    &mut &p3[..],
                    Image {
                        geometry: 2,
                        ..third
                    }
                )
                .is_err()
        );
        receive(&mut reader, &p3, third, 130);
    }

    #[test]
    fn bounds_truncation_and_auxiliary_codec_are_checked_before_decode() {
        let mut writer = Writer::new(config()).unwrap();
        let image = image(64, 64, 1, 0);
        let wire = packet(&mut writer, image, 80);
        assert!(
            Reader::default()
                .read(&mut &wire[..wire.len() - 1], image)
                .is_err()
        );
        assert!(
            Reader::default()
                .read(
                    &mut &wire[..],
                    Image {
                        main: false,
                        ..image
                    }
                )
                .is_err()
        );
        for bytes in [
            vec![2, 255, 255, 255, 255],
            vec![2, 8, 0, 0, 0, 255, 255, 255, 255],
            vec![3, 0, 0, 0, 0],
        ] {
            assert!(Reader::default().read(&mut &bytes[..], image).is_err());
        }
        assert!(video_codec::coded_size(0, 20).is_err());
        assert!(video_codec::coded_size(4097, 20).is_err());
        assert!(video_codec::from_nv12(&[], 1, 1, [1, 1], None).is_err());
        let oversized = Image {
            width: 4112,
            height: 48,
            geometry: 2,
            timestamp: 1,
            main: true,
        };
        let mut wire = vec![];
        let stats = writer
            .write(&mut wire, oversized, &pixels(oversized, 20), true)
            .unwrap();
        assert_ne!(stats.codec, "h264");
        assert!(stats.fallback.is_some());
        assert_eq!(
            Reader::default().read(&mut &wire[..], oversized).unwrap().0,
            pixels(oversized, 20)
        );
    }
}
