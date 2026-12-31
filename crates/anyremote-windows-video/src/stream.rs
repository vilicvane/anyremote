use crate::{codec, model::*};
use anyremote_windows_graphics::{ColorConverter, Device, Image, PixelFormat};
use std::sync::Arc;

/// Thread-bound, one-input/one-output encoder with no frame queue.
///
/// Construct and call it on one COM-compatible thread. `&mut self` supplies
/// backpressure. Drop unwanted raw frames *before* encoding. After a processing
/// failure, reconfigure with a newer generation or construct a new encoder.
pub struct Encoder {
    codec: codec::Encoder,
    converter: ColorConverter,
    device: Arc<Device>,
    description: StreamDescription,
    options: EncoderOptions,
    sequence: u64,
    timestamp: Option<i64>,
    force_idr: bool,
    poisoned: bool,
}
impl Encoder {
    /// Create an encoder, rejecting unsupported native formats/backends explicitly.
    pub fn new(
        device: Arc<Device>,
        description: StreamDescription,
        options: EncoderOptions,
    ) -> Result<Self> {
        let codec = make_encoder(&device, description, &options)?;
        let converter = ColorConverter::new(device.clone())?;
        Ok(Self {
            codec,
            converter,
            device,
            description,
            options,
            sequence: 0,
            timestamp: None,
            force_idr: true,
            poisoned: false,
        })
    }
    /// Current stream identity and visible extent.
    pub fn description(&self) -> StreamDescription {
        self.description
    }
    /// Human-readable native transform selected at initialization.
    pub fn backend_name(&self) -> &str {
        &self.codec.backend
    }
    /// Require an independently decodable IDR on the next successful encode.
    pub fn request_keyframe(&mut self) {
        self.force_idr = true;
    }
    /// Dynamically update the target mean and optional peak bitrate (bits/sec)
    /// on the live encoder without resetting the reference chain or bumping
    /// stream generation. Failures leave the encoder unpoisoned and usable.
    pub fn set_bitrate(&mut self, bitrate: u32, peak_bitrate: Option<u32>) -> Result<()> {
        if self.poisoned {
            return Err(Error::message(
                ErrorKind::ResetRequired,
                "encoder requires a new generation",
            ));
        }
        if bitrate == 0 || peak_bitrate.is_some_and(|peak| peak < bitrate) {
            return Err(Error::invalid(
                "bitrate must be positive and optional peak bitrate must be >= bitrate",
            ));
        }
        if self.options.bitrate == bitrate && self.options.peak_bitrate == peak_bitrate {
            return Ok(());
        }
        self.codec
            .set_bitrate(bitrate, peak_bitrate)
            .map_err(Error::from)?;
        self.options.bitrate = bitrate;
        self.options.peak_bitrate = peak_bitrate;
        Ok(())
    }
    /// Temporarily override or restore (`None`) the encoder's `MaxQP` ceiling
    /// without resetting the reference chain (used for static idle-settle
    /// refinement passes after motion stops).
    pub fn set_max_qp(&mut self, max_qp: Option<u32>) -> Result<()> {
        if self.poisoned {
            return Err(Error::message(
                ErrorKind::ResetRequired,
                "encoder requires a new generation",
            ));
        }
        self.codec.set_max_qp(max_qp).map_err(Error::from)
    }
    /// Replace the reference chain atomically with a strictly newer generation.
    /// Failure to construct the replacement leaves the previous encoder intact.
    pub fn reconfigure(
        &mut self,
        description: StreamDescription,
        options: EncoderOptions,
    ) -> Result<()> {
        if description.stream_id != self.description.stream_id
            || description.generation <= self.description.generation
        {
            return Err(Error::invalid(
                "reconfiguration requires the same stream and a newer generation",
            ));
        }
        let replacement = make_encoder(&self.device, description, &options)?;
        self.codec = replacement;
        self.description = description;
        self.options = options;
        self.sequence = 0;
        self.timestamp = None;
        self.force_idr = true;
        self.poisoned = false;
        Ok(())
    }
    /// Encode one premultiplied BGRA image. There are no B frames or delayed
    /// packets. Input must belong to this exact shared device and visible extent.
    /// Preflight validation/cancellation leaves the reference chain untouched;
    /// failures after processing starts require a newer encoder generation.
    pub fn encode(
        &mut self,
        image: &Image,
        timing: FrameTiming,
        wait: Wait<'_>,
    ) -> Result<EncodedFrame> {
        if self.poisoned {
            return Err(Error::message(
                ErrorKind::ResetRequired,
                "encoder requires a new generation",
            ));
        }
        timing.validate()?;
        if image.format() != PixelFormat::Bgra8
            || image.size() != self.description.size
            || !Arc::ptr_eq(image.device(), &self.device)
        {
            return Err(Error::invalid(
                "input must be same-device BGRA with the configured visible extent",
            ));
        }
        if self
            .timestamp
            .is_some_and(|last| timing.timestamp_100ns <= last)
        {
            return Err(Error::message(
                ErrorKind::StaleFrame,
                "encoder timestamps must strictly increase",
            ));
        }
        let sequence = self.sequence.checked_add(1).ok_or_else(|| {
            Error::message(
                ErrorKind::ResetRequired,
                "sequence exhausted; start a new generation",
            )
        })?;
        wait.check()?;
        let result = self.encode_inner(image, timing, sequence, wait);
        match result {
            Ok(frame) => {
                self.sequence = sequence;
                self.timestamp = Some(timing.timestamp_100ns);
                self.force_idr = false;
                Ok(frame)
            }
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }
    fn encode_inner(
        &mut self,
        image: &Image,
        timing: FrameTiming,
        sequence: u64,
        wait: Wait<'_>,
    ) -> Result<EncodedFrame> {
        let (color, alpha) =
            if self.options.alpha == AlphaMode::Preserve && !self.converter.is_opaque(image)? {
                let alpha = self.converter.extract_alpha(image)?.readback()?;
                if alpha.len() >= self.options.max_packet_bytes {
                    return Err(Error::invalid("alpha exceeds packet byte limit"));
                }
                (
                    self.converter.unpremultiply(image)?,
                    AlphaPlane::Full(alpha),
                )
            } else {
                (image.clone(), AlphaPlane::Opaque)
            };
        let nv12 = self
            .converter
            .to_nv12(&color, self.description.coded_size()?)?;
        wait.check()?;
        let (data, keyframe) = match self.options.backend {
            EncoderBackend::Hardware => self.codec.encode_image(
                &nv12,
                timing.timestamp_100ns,
                timing.duration_100ns,
                self.force_idr,
                &wait.native(),
            ),
            EncoderBackend::Software => self.codec.encode_nv12(
                &nv12.readback()?,
                timing.timestamp_100ns,
                timing.duration_100ns,
                self.force_idr,
                &wait.native(),
            ),
        }
        .map_err(Error::from)?;
        let packet = EncodedFrame::from_validated_parts(
            self.description,
            self.options.codec,
            sequence,
            timing,
            self.options.frame_rate,
            data,
            alpha,
            keyframe,
        )?;
        if packet.payload_len() > self.options.max_packet_bytes {
            return Err(Error::invalid(
                "combined color and alpha exceed packet byte limit",
            ));
        }
        if self.force_idr && !packet.is_keyframe() {
            return Err(Error::message(
                ErrorKind::ResetRequired,
                "encoder did not honor requested IDR",
            ));
        }
        wait.check()?;
        Ok(packet)
    }
}
fn make_encoder(
    device: &Arc<Device>,
    description: StreamDescription,
    options: &EncoderOptions,
) -> Result<codec::Encoder> {
    validate_limits(
        description,
        options.frame_rate,
        options.max_frame_bytes,
        options.max_packet_bytes,
    )?;
    if options.bitrate == 0
        || options.gop_frames == 0
        || options.qp.is_some_and(|q| q > 51)
        || options
            .peak_bitrate
            .is_some_and(|peak| peak < options.bitrate)
    {
        return Err(Error::invalid(
            "bitrate and GOP must be positive; optional QP must be in 0..=51; peak bitrate must be >= bitrate",
        ));
    }
    let (selection, gpu) = match options.backend {
        EncoderBackend::Hardware => (codec::Selection::Hardware, Some(device.clone())),
        EncoderBackend::Software => (codec::Selection::Software, None),
    };
    codec::Encoder::new(
        codec::Config {
            codec: options.codec,
            coded_size: description.coded_size()?,
            frame_rate: options.frame_rate,
            bitrate: options.bitrate,
            peak_bitrate: options.peak_bitrate,
            qp: options.qp,
            gop: options.gop_frames,
            max_sample_bytes: options.max_frame_bytes,
            max_packet_bytes: options.max_packet_bytes,
        },
        selection,
        gpu,
    )
    .map_err(Error::from)
}

/// Probe whether this D3D11 GPU exposes a working low-latency hardware encoder
/// MFT for `codec` (such as NVENC HEVC). Safe to call from either STA or MTA threads.
pub fn probe_hardware_encoder(device: Arc<Device>, codec: VideoCodec) -> bool {
    std::thread::Builder::new()
        .name("anyremote-video-enc-probe".into())
        .spawn(move || {
            let desc = StreamDescription {
                stream_id: 1,
                generation: 1,
                size: [256, 256],
            };
            let options = EncoderOptions {
                backend: EncoderBackend::Hardware,
                codec,
                bitrate: 2_000_000,
                peak_bitrate: Some(4_000_000),
                frame_rate: [60, 1],
                gop_frames: 60,
                alpha: AlphaMode::Opaque,
                ..Default::default()
            };
            Encoder::new(device, desc, options).is_ok()
        })
        .ok()
        .and_then(|handle| handle.join().ok())
        .unwrap_or(false)
}

/// Probe whether this D3D11 GPU exposes a working D3D11/DXVA low-latency
/// decoder MFT for `codec` (such as Microsoft HEVC Video Extension). Safe to
/// call from either STA or MTA threads.
pub fn probe_d3d11_decoder(device: Arc<Device>, codec: VideoCodec) -> bool {
    std::thread::Builder::new()
        .name("anyremote-video-dec-probe".into())
        .spawn(move || {
            codec::Decoder::new(
                codec,
                [256, 256],
                [60, 1],
                codec::DecodeSelection::D3d11,
                Some(device),
                16 * 1024 * 1024,
                4 * 1024 * 1024,
            )
            .is_ok()
        })
        .ok()
        .and_then(|handle| handle.join().ok())
        .unwrap_or(false)
}

#[derive(Clone, Copy, Default)]
struct ReceiveState {
    description: Option<StreamDescription>,
    codec: VideoCodec,
    rate: [u32; 2],
    sequence: u64,
    timestamp: Option<i64>,
    needs_keyframe: bool,
}
impl ReceiveState {
    fn check(&mut self, packet: &EncodedFrame) -> Result<bool> {
        let description = packet.description();
        let new_generation = if let Some(current) = self.description {
            if description.stream_id != current.stream_id {
                return Err(Error::invalid("decoder is bound to another stream ID"));
            }
            if description.generation < current.generation {
                return Err(Error::message(
                    ErrorKind::StaleFrame,
                    "old stream generation",
                ));
            }
            if description.generation == current.generation {
                if description != current
                    || packet.frame_rate() != self.rate
                    || packet.codec() != self.codec
                {
                    return Err(Error::invalid("format changed without a new generation"));
                }
                if packet.sequence() <= self.sequence
                    || self
                        .timestamp
                        .is_some_and(|last| packet.timing().timestamp_100ns <= last)
                {
                    return Err(Error::message(
                        ErrorKind::StaleFrame,
                        "old frame sequence or timestamp",
                    ));
                }
                false
            } else {
                true
            }
        } else {
            true
        };
        if new_generation {
            // Seeing a validated newer generation permanently retires the old
            // one, even if its first picture is lost or cannot be decoded.
            self.description = Some(description);
            self.codec = packet.codec();
            self.rate = packet.frame_rate();
            self.sequence = 0;
            self.timestamp = None;
            self.needs_keyframe = true;
        }
        let gap = !new_generation && self.sequence.checked_add(1) != Some(packet.sequence());
        if (new_generation || self.needs_keyframe || gap) && !packet.is_keyframe() {
            return Err(Error::message(
                ErrorKind::MissingKeyframe,
                "new, reset or discontinuous stream requires keyframe with parameter headers",
            ));
        }
        Ok(new_generation || self.needs_keyframe || gap)
    }
    fn accept(&mut self, packet: &EncodedFrame) {
        self.description = Some(packet.description());
        self.codec = packet.codec();
        self.rate = packet.frame_rate();
        self.sequence = packet.sequence();
        self.timestamp = Some(packet.timing().timestamp_100ns);
        self.needs_keyframe = false;
    }
}

/// Thread-bound decoder for one logical stream, with explicit loss recovery.
///
/// Sequence gaps require an IDR. Old/replayed packets are rejected without
/// damaging the current chain. Observing valid newer-generation metadata retires
/// the old generation permanently, even if the new picture cannot be decoded.
/// Native processing failure discards the decoder; the next accepted frame must
/// be an IDR. Retaining output images does not pin native decoder surfaces.
pub struct Decoder {
    codec: Option<codec::Decoder>,
    converter: ColorConverter,
    device: Arc<Device>,
    options: DecoderOptions,
    state: ReceiveState,
}
impl Decoder {
    /// Selected native decoder diagnostic, available after the first IDR.
    /// A D3D11 surface is not proof of hardware decode execution.
    pub fn backend_name(&self) -> Option<&str> {
        self.codec.as_ref().map(|codec| codec.backend.as_str())
    }

    /// Create a decoder shell; the first IDR determines its native media type.
    pub fn new(device: Arc<Device>, options: DecoderOptions) -> Result<Self> {
        validate_limits(
            StreamDescription {
                stream_id: 1,
                generation: 1,
                size: [1, 1],
            },
            [1, 1],
            options.max_frame_bytes,
            options.max_packet_bytes,
        )?;
        let converter = ColorConverter::new(device.clone())?;
        Ok(Self {
            codec: None,
            converter,
            device,
            options,
            state: ReceiveState::default(),
        })
    }
    /// Discard native references and require a later IDR. Stream identity and
    /// observed generation and accepted sequence remain bound so stale packets stay rejected.
    pub fn reset(&mut self) {
        self.codec = None;
        self.state.needs_keyframe = true;
    }
    /// Decode one complete packet, preserving timing, dimensions and alpha.
    /// Returns a premultiplied or opaque BGRA8 GPU image.
    pub fn decode(&mut self, packet: &EncodedFrame, wait: Wait<'_>) -> Result<DecodedFrame> {
        self.decode_with_mode(packet, wait, false)
    }
    /// Decode one complete packet in native GPU format: opaque frames stay in
    /// `PixelFormat::Nv12` (coded extent) so callers can fuse BT.709 color
    /// conversion directly into their swapchain backbuffer in a single GPU
    /// pass, while frames carrying an alpha plane still return premultiplied
    /// `PixelFormat::Bgra8` cropped to `packet.description().size`.
    pub fn decode_native(&mut self, packet: &EncodedFrame, wait: Wait<'_>) -> Result<DecodedFrame> {
        self.decode_with_mode(packet, wait, true)
    }
    fn prepare_codec(&mut self, packet: &EncodedFrame, wait: Wait<'_>) -> Result<bool> {
        validate_limits(
            packet.description(),
            packet.frame_rate(),
            self.options.max_frame_bytes,
            self.options.max_packet_bytes,
        )?;
        if packet.payload_len() > self.options.max_packet_bytes {
            return Err(Error::invalid("packet exceeds decoder byte limit"));
        }
        wait.check()?;
        let rebuild = match self.state.check(packet) {
            Ok(rebuild) => rebuild,
            Err(error) => {
                if error.kind() == ErrorKind::MissingKeyframe {
                    self.reset();
                }
                return Err(error);
            }
        };
        let fresh = rebuild || self.codec.is_none();
        if fresh {
            self.recreate_codec(packet)?;
        }
        Ok(fresh)
    }

    fn recreate_codec(&mut self, packet: &EncodedFrame) -> Result<()> {
        let (selection, gpu) = match self.options.backend {
            DecoderBackend::D3d11 => (codec::DecodeSelection::D3d11, Some(self.device.clone())),
            DecoderBackend::Software => (codec::DecodeSelection::Software, None),
        };
        match codec::Decoder::new(
            packet.codec(),
            packet.description().coded_size()?,
            packet.frame_rate(),
            selection,
            gpu,
            self.options.max_frame_bytes,
            self.options.max_packet_bytes,
        ) {
            Ok(codec) => {
                self.codec = Some(codec);
                Ok(())
            }
            Err(error) => {
                self.reset();
                Err(error.into())
            }
        }
    }

    fn should_retry_keyframe_with_fresh_codec(
        fresh_codec: bool,
        packet: &EncodedFrame,
        error: &Error,
        wait: Wait<'_>,
    ) -> bool {
        !fresh_codec
            && packet.is_keyframe()
            && !matches!(error.kind(), ErrorKind::Cancelled | ErrorKind::DeviceLost)
            && wait.check().is_ok()
    }

    fn decode_with_mode(
        &mut self,
        packet: &EncodedFrame,
        wait: Wait<'_>,
        preserve_nv12: bool,
    ) -> Result<DecodedFrame> {
        let fresh = self.prepare_codec(packet, wait)?;
        let result = match self.decode_inner(packet, wait, preserve_nv12) {
            Ok(frame) => Ok(frame),
            Err(error)
                if Self::should_retry_keyframe_with_fresh_codec(fresh, packet, &error, wait) =>
            {
                self.recreate_codec(packet)?;
                self.decode_inner(packet, wait, preserve_nv12)
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(frame) => {
                self.state.accept(packet);
                Ok(frame)
            }
            Err(error) => {
                self.reset();
                Err(error)
            }
        }
    }

    /// Advance the H.264 reference chain for a superseded intermediate frame
    /// without running GPU NV12 copy, D3D11 flush, or BGRA8 color conversion.
    pub fn decode_discard(&mut self, packet: &EncodedFrame, wait: Wait<'_>) -> Result<()> {
        let fresh = self.prepare_codec(packet, wait)?;
        let result = match self.decode_discard_inner(packet, wait) {
            Ok(()) => Ok(()),
            Err(error)
                if Self::should_retry_keyframe_with_fresh_codec(fresh, packet, &error, wait) =>
            {
                self.recreate_codec(packet)?;
                self.decode_discard_inner(packet, wait)
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                self.state.accept(packet);
                Ok(())
            }
            Err(error) => {
                self.reset();
                Err(error)
            }
        }
    }

    fn decode_discard_inner(&mut self, packet: &EncodedFrame, wait: Wait<'_>) -> Result<()> {
        let timing = packet.timing();
        self.codec
            .as_mut()
            .expect("decoder initialized before processing")
            .decode_discard(
                packet.data(),
                timing.timestamp_100ns,
                timing.duration_100ns,
                &wait.native(),
            )
            .map_err(Error::from)
    }
    fn decode_inner(
        &mut self,
        packet: &EncodedFrame,
        wait: Wait<'_>,
        preserve_nv12: bool,
    ) -> Result<DecodedFrame> {
        let codec = self
            .codec
            .as_mut()
            .expect("decoder initialized before processing");
        let timing = packet.timing();
        let size = packet.description().coded_size()?;
        let nv12 = match self.options.backend {
            DecoderBackend::D3d11 => codec
                .decode_image(
                    packet.data(),
                    timing.timestamp_100ns,
                    timing.duration_100ns,
                    &wait.native(),
                )
                .map_err(Error::from)?,
            DecoderBackend::Software => {
                let bytes = codec
                    .decode_nv12(
                        packet.data(),
                        timing.timestamp_100ns,
                        timing.duration_100ns,
                        &wait.native(),
                    )
                    .map_err(Error::from)?;
                self.device
                    .upload(PixelFormat::Nv12, size, &bytes, size[0])?
            }
        };
        let image = match packet.alpha() {
            AlphaPlane::Opaque if preserve_nv12 => nv12,
            AlphaPlane::Opaque => self
                .converter
                .to_bgra(&nv12)?
                .crop([0, 0], packet.description().size)?,
            AlphaPlane::Full(bytes) => {
                let color = self
                    .converter
                    .to_bgra(&nv12)?
                    .crop([0, 0], packet.description().size)?;
                let size = packet.description().size;
                let alpha = self.device.upload(PixelFormat::R8, size, bytes, size[0])?;
                self.converter.restore_alpha(&color, &alpha)?
            }
        };
        wait.check()?;
        Ok(DecodedFrame {
            image,
            description: packet.description(),
            sequence: packet.sequence(),
            timing,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(generation: u64, sequence: u64, keyframe: bool) -> EncodedFrame {
        let data = if keyframe {
            vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1]
        } else {
            vec![0, 0, 1, 0x41, 1]
        };
        EncodedFrame::from_parts(
            StreamDescription {
                stream_id: 4,
                generation,
                size: [301, 199],
            },
            sequence,
            FrameTiming {
                timestamp_100ns: sequence as i64 * 100,
                duration_100ns: 100,
            },
            [60, 1],
            data,
            AlphaPlane::Opaque,
        )
        .unwrap()
    }
    #[test]
    fn reference_chain_requires_idr_after_loss_and_reset() {
        let mut state = ReceiveState::default();
        assert_eq!(
            state.check(&packet(1, 1, false)).unwrap_err().kind(),
            ErrorKind::MissingKeyframe
        );
        assert!(state.check(&packet(1, 1, true)).unwrap());
        state.accept(&packet(1, 1, true));
        assert!(!state.check(&packet(1, 2, false)).unwrap());
        assert_eq!(
            state.check(&packet(1, 3, false)).unwrap_err().kind(),
            ErrorKind::MissingKeyframe
        );
        assert!(state.check(&packet(1, 3, true)).unwrap());
        state.needs_keyframe = true;
        assert_eq!(
            state.check(&packet(1, 2, false)).unwrap_err().kind(),
            ErrorKind::MissingKeyframe
        );
        assert!(state.check(&packet(1, 2, true)).unwrap());
    }
    #[test]
    fn old_generations_and_replays_do_not_replace_current_state() {
        let mut state = ReceiveState::default();
        state.accept(&packet(2, 7, true));
        for p in [packet(1, 9, true), packet(2, 7, true), packet(2, 6, false)] {
            assert_eq!(state.check(&p).unwrap_err().kind(), ErrorKind::StaleFrame);
        }
        assert!(!state.check(&packet(2, 8, false)).unwrap());
        assert_eq!(
            state.check(&packet(3, 1, false)).unwrap_err().kind(),
            ErrorKind::MissingKeyframe
        );
        assert!(state.check(&packet(3, 1, true)).unwrap());
    }

    #[test]
    fn observing_new_generation_prevents_rollback_after_failed_decode() {
        let mut state = ReceiveState::default();
        state.accept(&packet(1, 7, true));
        assert_eq!(
            state.check(&packet(2, 2, false)).unwrap_err().kind(),
            ErrorKind::MissingKeyframe
        );
        assert_eq!(
            state.check(&packet(1, 8, true)).unwrap_err().kind(),
            ErrorKind::StaleFrame
        );
        assert!(state.check(&packet(2, 3, true)).unwrap());
        // A native failure after check does not call accept; the floor persists.
        assert_eq!(
            state.check(&packet(1, 9, true)).unwrap_err().kind(),
            ErrorKind::StaleFrame
        );
        assert!(state.check(&packet(2, 4, true)).unwrap());
    }
    #[test]
    fn geometry_rate_stream_and_timestamp_cannot_drift_silently() {
        let mut state = ReceiveState::default();
        state.accept(&packet(1, 1, true));
        for (description, rate) in [
            (
                StreamDescription {
                    size: [300, 199],
                    ..packet(1, 2, false).description()
                },
                [60, 1],
            ),
            (
                StreamDescription {
                    stream_id: 5,
                    ..packet(1, 2, false).description()
                },
                [60, 1],
            ),
            (packet(1, 2, false).description(), [30, 1]),
        ] {
            let p = EncodedFrame::from_parts(
                description,
                2,
                packet(1, 2, false).timing(),
                rate,
                vec![0, 0, 1, 0x41, 1],
                AlphaPlane::Opaque,
            )
            .unwrap();
            assert_eq!(
                state.check(&p).unwrap_err().kind(),
                ErrorKind::InvalidArgument
            );
        }
        let mut p = packet(1, 2, false);
        p = EncodedFrame::from_parts(
            p.description(),
            p.sequence(),
            FrameTiming {
                timestamp_100ns: 100,
                duration_100ns: 100,
            },
            p.frame_rate(),
            p.data().to_vec(),
            p.alpha().clone(),
        )
        .unwrap();
        assert_eq!(state.check(&p).unwrap_err().kind(), ErrorKind::StaleFrame);
    }
    #[test]
    fn transport_reconstruction_checks_alpha_and_recovery_headers() {
        let p = packet(1, 1, true);
        assert!(
            EncodedFrame::from_parts(
                p.description(),
                1,
                p.timing(),
                [60, 1],
                vec![0, 0, 1, 0x65, 1],
                AlphaPlane::Opaque
            )
            .is_err()
        );
        assert!(
            EncodedFrame::from_parts(
                p.description(),
                1,
                p.timing(),
                [60, 1],
                p.data().to_vec(),
                AlphaPlane::Full(vec![255])
            )
            .is_err()
        );
        assert_eq!(p.description().coded_size().unwrap(), [304, 208]);
        assert!(validate_limits(p.description(), [60, 1], 1024, 512).is_err());
    }

    #[test]
    fn progressive_static_refinement_improves_low_bitrate_scene_psnr() {
        use crate::Cancellation;
        use anyremote_windows_graphics::DevicePolicy;
        use std::time::{Duration, Instant};

        let Ok(device) = Device::new(DevicePolicy::Hardware) else {
            return;
        };
        let size = [1920u32, 1080u32];
        let mut bgra = vec![0u8; (size[0] * size[1] * 4) as usize];
        // High-frequency crisp text/grid pattern that blurs noticeably at low bitrate.
        for y in 0..size[1] {
            for x in 0..size[0] {
                let idx = ((y * size[0] + x) * 4) as usize;
                let cell = ((x / 7) ^ (y / 9)) & 1;
                let glyph = ((x % 7 == 1 || y % 9 == 1) && ((x / 14 + y / 18) % 3 != 0)) as u8;
                let v = if glyph != 0 {
                    235u8
                } else if cell != 0 {
                    32u8
                } else {
                    18u8
                };
                bgra[idx] = v;
                bgra[idx + 1] = if glyph != 0 { 245 } else { v };
                bgra[idx + 2] = if glyph != 0 && (x / 28) % 2 == 0 {
                    180
                } else {
                    v
                };
                bgra[idx + 3] = 255;
            }
        }
        let image = device
            .upload(PixelFormat::Bgra8, size, &bgra, size[0] * 4)
            .unwrap();
        let luma_psnr = |decoded: &[u8]| -> f64 {
            let mut mse = 0.0f64;
            let count = (size[0] * size[1]) as usize;
            for i in 0..count {
                let r0 = f64::from(bgra[i * 4 + 2]);
                let g0 = f64::from(bgra[i * 4 + 1]);
                let b0 = f64::from(bgra[i * 4]);
                let y0 = 0.2126 * r0 + 0.7152 * g0 + 0.0722 * b0;
                let r1 = f64::from(decoded[i * 4 + 2]);
                let g1 = f64::from(decoded[i * 4 + 1]);
                let b1 = f64::from(decoded[i * 4]);
                let y1 = 0.2126 * r1 + 0.7152 * g1 + 0.0722 * b1;
                let d = y0 - y1;
                mse += d * d;
            }
            mse /= count as f64;
            if mse <= 1e-9 {
                99.0
            } else {
                10.0 * (255.0 * 255.0 / mse).log10()
            }
        };

        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let desc = StreamDescription {
                stream_id: 1,
                generation: 1,
                size,
            };
            let opts = EncoderOptions {
                backend: EncoderBackend::Hardware,
                codec,
                frame_rate: [60, 1],
                bitrate: 1_500_000,
                peak_bitrate: Some(2_250_000),
                gop_frames: 600,
                ..Default::default()
            };
            let Ok(mut enc) = Encoder::new(device.clone(), desc, opts) else {
                continue;
            };
            let mut dec = Decoder::new(
                device.clone(),
                DecoderOptions {
                    backend: DecoderBackend::D3d11,
                    ..Default::default()
                },
            )
            .unwrap();
            let cancel = Cancellation::new().unwrap();
            let wait = || Wait {
                deadline: Instant::now() + Duration::from_secs(5),
                cancellation: &cancel,
            };

            // Frame 0: blurry low-bitrate initial scene switch (IDR at 1.5 Mbps).
            let f0 = enc
                .encode(
                    &image,
                    FrameTiming {
                        timestamp_100ns: 1_000_000,
                        duration_100ns: 166_667,
                    },
                    wait(),
                )
                .unwrap();
            let d0 = dec.decode(&f0, wait()).unwrap().image().readback().unwrap();
            let psnr0 = luma_psnr(&d0);

            // Now temporarily bump bitrate to 28 Mbps (static settle boost) and encode 8 P-frames.
            enc.set_bitrate(28_000_000, Some(42_000_000)).unwrap();
            enc.set_max_qp(Some(16)).unwrap();
            let mut trace_boost = String::new();
            let mut psnrs = Vec::new();
            for step in 1..=8i64 {
                let fp = enc
                    .encode(
                        &image,
                        FrameTiming {
                            timestamp_100ns: 1_000_000 + step * 166_667,
                            duration_100ns: 166_667,
                        },
                        wait(),
                    )
                    .unwrap();
                let dp = dec.decode(&fp, wait()).unwrap().image().readback().unwrap();
                let psnr = luma_psnr(&dp);
                psnrs.push(psnr);
                trace_boost.push_str(&format!(
                    " p{step}={psnr:.1}dB/{:.1}KB",
                    fp.data().len() as f64 / 1024.0
                ));
            }
            // Restore bitrate back to 1.5 Mbps and MaxQP back to default.
            enc.set_bitrate(1_500_000, Some(2_250_000)).unwrap();
            enc.set_max_qp(None).unwrap();

            eprintln!(
                "{codec:?} BOOST(1.5M->28M P-frames): f0={psnr0:.1}dB/{:.1}KB{trace_boost}",
                f0.data().len() as f64 / 1024.0
            );
            assert!(
                *psnrs.last().unwrap() > psnr0 + 8.0,
                "{codec:?} progressive static refinement did not sharpen enough: f0={psnr0:.1} -> {psnrs:?}"
            );
        }
    }

    #[test]
    fn mid_stream_keyframe_failure_on_reused_decoder_rebuilds_and_recovers_in_place() {
        use crate::Cancellation;
        use anyremote_windows_graphics::DevicePolicy;
        use std::time::{Duration, Instant};

        let device = Device::new(DevicePolicy::Warp).unwrap();
        let desc = StreamDescription {
            stream_id: 91,
            generation: 1,
            size: [64, 64],
        };
        let mut enc = Encoder::new(
            device.clone(),
            desc,
            EncoderOptions {
                backend: EncoderBackend::Software,
                codec: VideoCodec::H264,
                frame_rate: [60, 1],
                bitrate: 1_000_000,
                gop_frames: 600,
                ..Default::default()
            },
        )
        .unwrap();
        let cancel = Cancellation::new().unwrap();
        let wait = || Wait {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancel,
        };
        let solid = |color: [u8; 4]| {
            let mut pixels = Vec::with_capacity(64 * 64 * 4);
            for _ in 0..(64 * 64) {
                pixels.extend_from_slice(&color);
            }
            device
                .upload(PixelFormat::Bgra8, [64, 64], &pixels, 64 * 4)
                .unwrap()
        };

        // Sequence: IDR #1 -> P #2 -> mid-generation IDR #3 -> P #4 -> IDR #5 -> P #6.
        let mut packets = Vec::new();
        let colors = [
            [40, 180, 70, 255],
            [180, 60, 50, 255],
            [50, 90, 220, 255],
            [210, 180, 40, 255],
            [140, 60, 190, 255],
            [60, 200, 190, 255],
        ];
        for (idx, color) in colors.into_iter().enumerate() {
            if idx == 2 || idx == 4 {
                enc.request_keyframe();
            }
            let frame = enc
                .encode(
                    &solid(color),
                    FrameTiming {
                        timestamp_100ns: (idx as i64) * 166_667,
                        duration_100ns: 166_667,
                    },
                    wait(),
                )
                .unwrap();
            packets.push((frame, color));
        }
        assert!(packets[0].0.is_keyframe());
        assert!(!packets[1].0.is_keyframe());
        assert!(packets[2].0.is_keyframe());
        assert!(!packets[3].0.is_keyframe());
        assert!(packets[4].0.is_keyframe());
        assert!(!packets[5].0.is_keyframe());

        // 1. Reused decoder failure on mid-stream IDR recovers in-place on `decode`,
        //    and the immediately following P-frame decodes cleanly.
        let mut dec = Decoder::new(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..Default::default()
            },
        )
        .unwrap();
        dec.decode(&packets[0].0, wait()).unwrap();
        dec.decode(&packets[1].0, wait()).unwrap();
        dec.codec.as_mut().unwrap().poison_for_test();
        let recovered = dec.decode(&packets[2].0, wait()).unwrap();
        let sample = recovered
            .image()
            .crop([32, 32], [1, 1])
            .unwrap()
            .readback()
            .unwrap();
        for (ch, (&got, &expected)) in sample.iter().zip(&packets[2].1).take(3).enumerate() {
            assert!(
                (i16::from(got) - i16::from(expected)).abs() <= 16,
                "recovered IDR channel {ch}: got {got} expected {expected}",
            );
        }
        dec.decode(&packets[3].0, wait()).unwrap();

        // 2. Reused decoder failure on mid-stream IDR also recovers in-place on
        //    `decode_discard`, keeping DPB valid for the next P-frame.
        dec.codec.as_mut().unwrap().poison_for_test();
        dec.decode_discard(&packets[4].0, wait()).unwrap();
        let after_discard = dec.decode(&packets[5].0, wait()).unwrap();
        assert_eq!(after_discard.sequence(), packets[5].0.sequence());

        // 3. P-frame failure on a reused decoder must NOT retry; it resets and
        //    requires a keyframe.
        let mut dec_p = Decoder::new(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..Default::default()
            },
        )
        .unwrap();
        dec_p.decode(&packets[0].0, wait()).unwrap();
        dec_p.codec.as_mut().unwrap().poison_for_test();
        let err = dec_p
            .decode(&packets[1].0, wait())
            .err()
            .expect("poisoned P-frame decode must fail without retrying");
        assert_eq!(err.kind(), ErrorKind::ResetRequired);
        assert!(dec_p.codec.is_none());
        assert_eq!(
            dec_p
                .decode(&packets[3].0, wait())
                .err()
                .expect("subsequent P-frame must require a keyframe")
                .kind(),
            ErrorKind::MissingKeyframe
        );

        // 4. Retry policy explicitly rejects fresh decoders, cancelled waits,
        //    and DeviceLost errors.
        let platform_err = Error::message(ErrorKind::Platform, "need more input");
        let cancelled_err = Error::message(ErrorKind::Cancelled, "cancelled");
        let lost_err = Error::message(ErrorKind::DeviceLost, "device lost");
        assert!(Decoder::should_retry_keyframe_with_fresh_codec(
            false,
            &packets[2].0,
            &platform_err,
            wait()
        ));
        assert!(!Decoder::should_retry_keyframe_with_fresh_codec(
            true,
            &packets[2].0,
            &platform_err,
            wait()
        ));
        assert!(!Decoder::should_retry_keyframe_with_fresh_codec(
            false,
            &packets[1].0,
            &platform_err,
            wait()
        ));
        assert!(!Decoder::should_retry_keyframe_with_fresh_codec(
            false,
            &packets[2].0,
            &cancelled_err,
            wait()
        ));
        assert!(!Decoder::should_retry_keyframe_with_fresh_codec(
            false,
            &packets[2].0,
            &lost_err,
            wait()
        ));
    }
}
