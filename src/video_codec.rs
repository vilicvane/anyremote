//! One-input/one-output low-latency H.264. Each owner stays on its MTA thread.
//! Hardware events wake a bounded wait; there is no polling or frame timer.
use anyhow::{Context, Result, bail, ensure};
use std::{
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_NOTIMPL, E_OUTOFMEMORY},
        Media::MediaFoundation::*,
        System::{Com::*, Variant::VARIANT},
    },
    core::{GUID, Interface, Ref, implement},
};

const MAX_MEDIA_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PACKET_BYTES: usize = 16 * 1024 * 1024;
// Nominal codec rate only; capture and presentation have no pacing timer.
pub const FPS: u32 = 60;

pub struct Runtime {
    _thread: PhantomData<Rc<()>>,
}
impl Runtime {
    pub fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            unsafe {
                CoUninitialize();
            }
            return Err(e.into());
        }
        Ok(Self {
            _thread: PhantomData,
        })
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

pub fn coded_size(w: u32, h: u32) -> Result<[u32; 2]> {
    ensure!(
        w > 0 && h > 0 && w <= 4096 && h <= 2304,
        "H.264 size exceeds 4096x2304"
    );
    Ok([(w + 15) & !15, (h + 15) & !15].map(|n| n.max(48)))
}
fn media_type(subtype: &GUID, size: [u32; 2]) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(size[0]) << 32) | u64::from(size[1]),
        )?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}
fn ids(t: &IMFTransform) -> Result<(u32, u32)> {
    let (mut a, mut b) = (0, 0);
    unsafe {
        t.GetStreamCount(&mut a, &mut b)?;
    }
    ensure!(a == 1 && b == 1, "Codec requires one input and output");
    let (mut i, mut o) = ([0], [0]);
    if let Err(e) = unsafe { t.GetStreamIDs(&mut i, &mut o) }
        && e.code() != E_NOTIMPL
    {
        return Err(e.into());
    }
    Ok((i[0], o[0]))
}
fn set(t: &IMFTransform, k: &GUID, v: VARIANT) -> Result<()> {
    unsafe {
        t.cast::<ICodecAPI>()?.SetValue(k, &v)?;
    }
    Ok(())
}
fn start(t: &IMFTransform) -> Result<()> {
    unsafe {
        t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
    }
    Ok(())
}

#[implement(IMFAsyncCallback)]
struct EventCallback {
    generator: IMFMediaEventGenerator,
    tx: mpsc::Sender<windows::core::Result<IMFMediaEvent>>,
}
impl IMFAsyncCallback_Impl for EventCallback_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }
    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        let value = result
            .ok()
            .and_then(|r| unsafe { self.generator.EndGetEvent(r) });
        let _ = self.tx.send(value);
        Ok(())
    }
}
struct Events {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    rx: mpsc::Receiver<windows::core::Result<IMFMediaEvent>>,
    inputs: u32,
}
impl Events {
    fn new(t: &IMFTransform) -> Result<Self> {
        let generator: IMFMediaEventGenerator = t.cast()?;
        let (tx, rx) = mpsc::channel();
        let callback: IMFAsyncCallback = EventCallback {
            generator: generator.clone(),
            tx,
        }
        .into();
        unsafe {
            generator.BeginGetEvent(&callback, None)?;
        }
        Ok(Self {
            generator,
            callback,
            rx,
            inputs: 0,
        })
    }
    fn next(&mut self, deadline: Instant) -> Result<u32> {
        let event = self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("H.264 hardware event deadline")??;
        unsafe {
            event.GetStatus()?.ok()?;
            let kind = event.GetType()?;
            self.generator.BeginGetEvent(&self.callback, None)?;
            Ok(kind)
        }
    }
    fn input(&mut self, deadline: Instant) -> Result<()> {
        while self.inputs == 0 {
            let kind = self.next(deadline)?;
            ensure!(
                kind != METransformHaveOutput.0 as u32,
                "Unexpected delayed hardware output"
            );
            if kind == METransformNeedInput.0 as u32 {
                self.inputs += 1;
            }
        }
        self.inputs -= 1;
        Ok(())
    }
    fn output(&mut self, deadline: Instant) -> Result<()> {
        loop {
            let kind = self.next(deadline)?;
            if kind == METransformHaveOutput.0 as u32 {
                return Ok(());
            }
            if kind == METransformNeedInput.0 as u32 {
                self.inputs += 1;
                ensure!(self.inputs <= 16, "Unbounded encoder input requests");
            }
        }
    }
}

pub struct Encoder {
    transform: IMFTransform,
    activation: Option<IMFActivate>,
    events: Option<Events>,
    input: u32,
    output: u32,
    pub backend: String,
    pub size: [u32; 2],
    pub bitrate: u32,
    pub qp: u8,
    time: Option<i64>,
    index: u64,
    gpu_device: Option<Arc<crate::gpu_video::Device>>,
    _device_manager: Option<IMFDXGIDeviceManager>,
    _runtime: Runtime,
}
impl Encoder {
    pub fn new(size: [u32; 2], bitrate: u32, hardware: bool) -> Result<Self> {
        Self::with_quality(size, bitrate, hardware, 0)
    }
    /// qp=0 selects CBR; 16..=51 selects quality-based VBR (lower is sharper).
    pub fn with_quality(size: [u32; 2], bitrate: u32, hardware: bool, qp: u8) -> Result<Self> {
        Self::create(size, bitrate, hardware, qp, None)
    }
    pub fn with_gpu(
        size: [u32; 2],
        bitrate: u32,
        qp: u8,
        device: Arc<crate::gpu_video::Device>,
    ) -> Result<Self> {
        Self::create(size, bitrate, true, qp, Some(device))
    }
    fn create(
        size: [u32; 2],
        bitrate: u32,
        hardware: bool,
        qp: u8,
        gpu: Option<Arc<crate::gpu_video::Device>>,
    ) -> Result<Self> {
        let runtime = Runtime::new()?;
        ensure!(qp == 0 || (16..=51).contains(&qp), "Invalid H.264 quality");
        ensure!(size == coded_size(size[0], size[1])?, "Invalid coded size");
        ensure!(
            (100_000..=100_000_000).contains(&bitrate),
            "Invalid video bitrate"
        );
        let mut failures = Vec::new();
        if hardware {
            let candidates = match activations() {
                Ok(candidates) => candidates,
                Err(e) => {
                    failures.push(format!("Hardware enumeration: {e:#}"));
                    vec![]
                }
            };
            for a in candidates {
                match unsafe { a.ActivateObject::<IMFTransform>() }
                    .map_err(anyhow::Error::from)
                    .and_then(|t| {
                        Self::configure(t, Some(a.clone()), size, bitrate, qp, gpu.clone())
                    }) {
                    Ok(mut e) => {
                        e._runtime = runtime;
                        return Ok(e);
                    }
                    Err(e) => {
                        failures.push(format!("{e:#}"));
                        unsafe {
                            let _ = a.ShutdownObject();
                        }
                    }
                }
            }
        }
        ensure!(
            gpu.is_none(),
            "D3D11 texture encoding unavailable: {failures:?}"
        );
        let t = unsafe { CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }?;
        let mut e = Self::configure(t, None, size, bitrate, qp, None).with_context(|| {
            format!("Software H.264 configuration; hardware failures: {failures:?}")
        })?;
        e._runtime = runtime;
        Ok(e)
    }
    fn configure(
        t: IMFTransform,
        activation: Option<IMFActivate>,
        size: [u32; 2],
        bitrate: u32,
        qp: u8,
        gpu_device: Option<Arc<crate::gpu_video::Device>>,
    ) -> Result<Self> {
        // Retain an apartment/MF reference after every COM field has been released.
        let runtime = Runtime::new()?;
        let attributes = unsafe { t.GetAttributes() }?;
        let asynchronous = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if asynchronous {
            unsafe {
                attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
        }
        let device_manager = if let Some(device) = &gpu_device {
            unsafe {
                ensure!(
                    attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
                    "Encoder is not D3D11 aware"
                );
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.context("Missing encoder device manager")?;
                manager.ResetDevice(&device.raw, token)?;
                t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                Some(manager)
            }
        } else {
            None
        };
        set(&t, &CODECAPI_AVLowLatencyMode, VARIANT::from(true))
            .context("Enable low-latency encoding")?;
        set(
            &t,
            &CODECAPI_AVEncCommonRateControlMode,
            VARIANT::from(if qp == 0 {
                eAVEncCommonRateControlMode_CBR.0
            } else {
                eAVEncCommonRateControlMode_Quality.0
            } as u32),
        )?;
        set(&t, &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate))?;
        if qp != 0 {
            set(
                &t,
                &CODECAPI_AVEncVideoEncodeQP,
                VARIANT::from(u64::from(qp)),
            )?;
        }
        let _ = set(&t, &CODECAPI_AVEncCommonQualityVsSpeed, VARIANT::from(0u32));
        let _ = set(
            &t,
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            VARIANT::from(0u32),
        );
        let _ = set(&t, &CODECAPI_AVEncMPVGOPSize, VARIANT::from(FPS * 2));
        let (input, output) = ids(&t)?;
        let out = media_type(&MFVideoFormat_H264, size)?;
        unsafe {
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?;
            t.SetOutputType(output, &out, 0)
                .context("Set H.264 output type")?;
        }
        let inp = media_type(&MFVideoFormat_NV12, size)?;
        unsafe {
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, size[0])?;
            inp.SetUINT32(&MF_MT_SAMPLE_SIZE, size[0] * size[1] * 3 / 2)?;
            t.SetInputType(input, &inp, 0)
                .context("Set NV12 input type")?;
        }
        let backend = if let Some(a) = &activation {
            let mut name = vec![0u16; 256];
            let mut n = 0;
            unsafe { a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, Some(&mut n)) }?;
            format!(
                "hardware: {}",
                String::from_utf16_lossy(&name[..n as usize])
            )
        } else {
            "software: Microsoft H.264".into()
        };
        let events = if asynchronous {
            Some(Events::new(&t)?)
        } else {
            None
        };
        start(&t)?;
        Ok(Self {
            transform: t,
            activation,
            events,
            input,
            output,
            backend,
            size,
            bitrate,
            qp,
            time: None,
            index: 0,
            gpu_device,
            _device_manager: device_manager,
            _runtime: runtime,
        })
    }
    pub fn encode(&mut self, nv12: &[u8], timestamp: i64) -> Result<Vec<u8>> {
        ensure!(
            nv12.len() == (self.size[0] * self.size[1] * 3 / 2) as usize,
            "NV12 length differs"
        );
        self.encode_input(Some(nv12), None, timestamp)
    }
    pub fn encode_gpu(
        &mut self,
        image: &crate::gpu_video::Image,
        timestamp: i64,
    ) -> Result<Vec<u8>> {
        ensure!(
            self.gpu_device
                .as_ref()
                .is_some_and(|d| d.raw == image.device.raw)
                && image.size == self.size
                && image.origin == [0, 0],
            "Encoder GPU input mismatch"
        );
        self.encode_input(None, Some(image), timestamp)
    }
    fn encode_input(
        &mut self,
        nv12: Option<&[u8]>,
        gpu: Option<&crate::gpu_video::Image>,
        timestamp: i64,
    ) -> Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        if let Some(events) = &mut self.events {
            events.input(deadline)?;
        }
        let next = self
            .time
            .map(|t| t.checked_add(1).context("Video timestamp exhausted"))
            .transpose()?
            .unwrap_or(0);
        let time = timestamp.max(next);
        let duration = self
            .time
            .map_or(10_000_000 / i64::from(FPS), |t| (time - t).max(1));
        let mut info = MFT_INPUT_STREAM_INFO::default();
        unsafe {
            self.transform.GetInputStreamInfo(self.input, &mut info)?;
        }
        let sample = if let Some(image) = gpu {
            unsafe {
                let buffer = MFCreateDXGISurfaceBuffer(
                    &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D::IID,
                    &image.texture,
                    image.subresource,
                    false,
                )?;
                buffer.SetCurrentLength(self.size[0] * self.size[1] * 3 / 2)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(time)?;
                sample.SetSampleDuration(duration)?;
                sample
            }
        } else {
            sample(
                nv12.context("Missing encoder input")?,
                time,
                duration,
                info.cbAlignment,
                info.cbSize,
            )?
        };
        if self.index == 0 {
            unsafe {
                sample.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
            }
            let _ = set(
                &self.transform,
                &CODECAPI_AVEncVideoForceKeyFrame,
                VARIANT::from(true),
            );
        }
        unsafe { self.transform.ProcessInput(self.input, &sample, 0) }
            .context("H.264 encoder input")?;
        if let Some(events) = &mut self.events {
            events.output(deadline)?;
        }
        let out = output_sample(&self.transform, self.output)?
            .context("Encoder produced no frame in low-latency mode")?;
        let mut bytes = bytes(&out)?;
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_PACKET_BYTES,
            "H.264 packet exceeds bound"
        );
        if self.index == 0 && (!nal_types(&bytes).contains(&7) || !nal_types(&bytes).contains(&8)) {
            let t = unsafe { self.transform.GetOutputCurrentType(self.output) }?;
            let n = unsafe { t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.unwrap_or(0) as usize;
            if n > 0 && n <= 65536 {
                let mut config = vec![0; n];
                unsafe {
                    t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut config, None)?;
                }
                config.extend(bytes);
                bytes = config;
            }
        }
        if self.index == 0 {
            let n = nal_types(&bytes);
            ensure!(
                n.contains(&5) && n.contains(&7) && n.contains(&8),
                "First H.264 access unit must contain IDR/SPS/PPS"
            );
        }
        if let Ok(output_time) = unsafe { out.GetSampleTime() } {
            ensure!(output_time == time, "Encoder reordered a frame");
        }
        self.time = Some(time);
        self.index += 1;
        Ok(bytes)
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Some(a) = &self.activation {
                let _ = a.ShutdownObject();
            }
        }
    }
}

pub struct Decoder {
    transform: IMFTransform,
    input: u32,
    output: u32,
    size: [u32; 2],
    device_manager: Option<IMFDXGIDeviceManager>,
    gpu_output: Option<crate::gpu_video::DecoderOutput>,
    decoded: bool,
    pub backend: String,
    pub fallback: Option<String>,
    _runtime: Runtime,
}
impl Decoder {
    pub fn new(size: [u32; 2]) -> Result<Self> {
        Self::with_hardware(size, true)
    }
    pub fn with_hardware(size: [u32; 2], hardware: bool) -> Result<Self> {
        if hardware {
            match Self::configure(size, true) {
                Ok(decoder) => return Ok(decoder),
                Err(error) => {
                    let mut decoder = Self::configure(size, false)?;
                    decoder.fallback = Some(format!("D3D11 decoder initialization: {error:#}"));
                    return Ok(decoder);
                }
            }
        }
        Self::configure(size, false)
    }
    fn configure(size: [u32; 2], hardware: bool) -> Result<Self> {
        let runtime = Runtime::new()?;
        ensure!(
            size == coded_size(size[0], size[1])?,
            "Invalid decoder size"
        );
        let t: IMFTransform =
            unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }?;
        unsafe {
            let a = t.GetAttributes()?;
            a.SetUINT32(&MF_LOW_LATENCY, 1)?;
            a.SetUINT32(&CODECAPI_AVDecVideoAcceleration_H264, u32::from(hardware))?;
            a.SetUINT32(&CODECAPI_AVDecVideoMaxCodedWidth, size[0])?;
            a.SetUINT32(&CODECAPI_AVDecVideoMaxCodedHeight, size[1])?;
        }
        let mut gpu_output = None;
        let device_manager = if hardware {
            unsafe {
                ensure!(
                    t.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE)? != 0,
                    "Decoder is not D3D11 aware"
                );
                let device = crate::gpu_video::Device::new()?;
                gpu_output = Some(crate::gpu_video::DecoderOutput::new(device.clone(), size)?);
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.context("DXGI device manager missing")?;
                manager.ResetDevice(&device.raw, token)?;
                t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                Some(manager)
            }
        } else {
            None
        };
        let (input, output) = ids(&t)?;
        unsafe {
            t.SetInputType(input, &media_type(&MFVideoFormat_H264, size)?, 0)?;
        }
        select_nv12(&t, output, size)?;
        start(&t)?;
        Ok(Self {
            transform: t,
            input,
            output,
            size,
            device_manager,
            gpu_output,
            decoded: false,
            backend: if hardware {
                "d3d11: awaiting first decoded surface"
            } else {
                "software: Microsoft H.264"
            }
            .into(),
            fallback: None,
            _runtime: runtime,
        })
    }
    pub fn decode(&mut self, encoded: &[u8], time: i64) -> Result<Vec<u8>> {
        let out = self.next_sample(encoded, time)?;
        self.read_sample(&out)
    }
    pub fn decode_image(
        &mut self,
        encoded: &[u8],
        time: i64,
        size: [u32; 2],
        alpha: &crate::video_alpha::Alpha,
    ) -> Result<crate::gpu_video::Pixels> {
        ensure!(
            size[0] > 0 && size[1] > 0 && size[0] <= self.size[0] && size[1] <= self.size[1],
            "Invalid decoded image size"
        );
        alpha.validate(size)?;
        let out = self.next_sample(encoded, time)?;
        if let Some(gpu) = &self.gpu_output {
            let result = (|| -> Result<crate::gpu_video::Image> {
                let b = unsafe { out.GetBufferByIndex(0) }?;
                let dxgi: IMFDXGIBuffer = b.cast()?;
                let mut raw = std::ptr::null_mut();
                unsafe {
                    dxgi.GetResource(
                        &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D::IID,
                        &mut raw,
                    )?;
                }
                ensure!(!raw.is_null(), "Missing decoded texture");
                let texture =
                    unsafe { windows::Win32::Graphics::Direct3D11::ID3D11Texture2D::from_raw(raw) };
                gpu.restore(
                    &texture,
                    unsafe { dxgi.GetSubresourceIndex() }?,
                    size,
                    alpha,
                )
            })();
            match result {
                Ok(image) => {
                    self.backend = "d3d11: GPU surface".into();
                    return Ok(crate::gpu_video::Pixels::Gpu(image));
                }
                Err(error) => {
                    self.fallback = Some(format!("GPU presentation conversion: {error:#}"));
                    self.gpu_output = None;
                }
            }
        }
        let nv12 = self.read_sample(&out)?;
        Ok(crate::gpu_video::Pixels::Cpu(from_nv12(
            &nv12,
            size[0],
            size[1],
            self.size,
            alpha.full(size)?.as_deref(),
        )?))
    }
    fn next_sample(&mut self, encoded: &[u8], time: i64) -> Result<IMFSample> {
        match self.decode_sample(encoded, time) {
            Ok(data) => {
                self.decoded = true;
                Ok(data)
            }
            Err(error) if !self.decoded && self.device_manager.is_some() => {
                // Only the initial IDR can be replayed into a fresh decoder.
                // A later device failure closes this stream; never silently lose
                // reference pictures by feeding a P frame to a software decoder.
                let nals = nal_types(encoded);
                ensure!(
                    nals.contains(&5) && nals.contains(&7) && nals.contains(&8),
                    "D3D11 decoder failed without an initial IDR: {error:#}"
                );
                let mut software = Self::configure(self.size, false)?;
                software.fallback = Some(format!("D3D11 first frame: {error:#}"));
                let data = software.decode_sample(encoded, time)?;
                software.decoded = true;
                *self = software;
                Ok(data)
            }
            Err(error) => Err(error),
        }
    }
    fn decode_sample(&mut self, encoded: &[u8], time: i64) -> Result<IMFSample> {
        ensure!(
            !encoded.is_empty() && encoded.len() <= MAX_PACKET_BYTES,
            "Invalid coded sample length"
        );
        let sample = sample(encoded, time, 10_000_000 / i64::from(FPS), 16, 0)?;
        unsafe { self.transform.ProcessInput(self.input, &sample, 0) }
            .context("H.264 decoder input")?;
        for _ in 0..4 {
            match output_sample(&self.transform, self.output) {
                Ok(Some(out)) => {
                    if let Ok(t) = unsafe { out.GetSampleTime() } {
                        ensure!(t == time, "Decoder reordered a frame");
                    }
                    let ty = unsafe { self.transform.GetOutputCurrentType(self.output) }?;
                    let size = unsafe { ty.GetUINT64(&MF_MT_FRAME_SIZE) }?;
                    ensure!(
                        [(size >> 32) as u32, size as u32] == self.size,
                        "Unexpected H.264 output size"
                    );
                    return Ok(out);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    select_nv12(&self.transform, self.output, self.size)?
                }
                Err(e) => {
                    return Err(e)
                        .context("Low-latency H.264 output; every input must produce a frame");
                }
                Ok(None) => bail!("Decoder returned no frame"),
            }
        }
        bail!("Too many H.264 format changes")
    }
    fn read_sample(&mut self, out: &IMFSample) -> Result<Vec<u8>> {
        let ty = unsafe { self.transform.GetOutputCurrentType(self.output) }?;
        let buffer = unsafe { out.ConvertToContiguousBuffer() }?;
        self.backend = if self.device_manager.is_some() && buffer.cast::<IMFDXGIBuffer>().is_ok() {
            "d3d11: Microsoft H.264"
        } else {
            "software: Microsoft H.264"
        }
        .into();
        if let Ok(two) = buffer.cast::<IMF2DBuffer>() {
            let n = unsafe { two.GetContiguousLength() }? as usize;
            ensure!(
                n == self.size[0] as usize * self.size[1] as usize * 3 / 2,
                "Unexpected NV12 contiguous layout"
            );
            let mut data = vec![0; n];
            unsafe {
                two.ContiguousCopyTo(&mut data)?;
            }
            return Ok(data);
        }
        let data = bytes(out)?;
        let stride =
            unsafe { ty.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.unwrap_or(self.size[0]) as usize;
        let [w, h] = self.size.map(|x| x as usize);
        ensure!(
            stride >= w && stride <= 16384 && data.len() >= stride * h * 3 / 2,
            "NV12 output buffer layout invalid"
        );
        let mut packed = Vec::with_capacity(w * h * 3 / 2);
        for row in 0..h * 3 / 2 {
            packed.extend_from_slice(&data[row * stride..row * stride + w]);
        }
        Ok(packed)
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}
fn select_nv12(t: &IMFTransform, id: u32, size: [u32; 2]) -> Result<()> {
    for index in 0..64 {
        let ty = unsafe { t.GetOutputAvailableType(id, index) }?;
        if unsafe { ty.GetGUID(&MF_MT_SUBTYPE) }? == MFVideoFormat_NV12 {
            let s = unsafe { ty.GetUINT64(&MF_MT_FRAME_SIZE) }?;
            ensure!(
                [(s >> 32) as u32, s as u32] == size,
                "Decoder negotiated unexpected dimensions: {}x{}, expected {}x{}",
                s >> 32,
                s as u32,
                size[0],
                size[1]
            );
            unsafe {
                t.SetOutputType(id, &ty, 0)?;
            }
            return Ok(());
        }
    }
    bail!("No NV12 decoder output")
}

fn output_sample(t: &IMFTransform, id: u32) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let info = t.GetOutputStreamInfo(id)?;
        let supplied = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        let sample = if supplied {
            None
        } else {
            if info.cbSize as usize > MAX_MEDIA_BYTES {
                return Err(windows::core::Error::from_hresult(E_OUTOFMEMORY));
            }
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateAlignedMemoryBuffer(
                info.cbSize.max(1),
                alignment(info.cbAlignment)?,
            )?)?;
            Some(s)
        };
        let mut out = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: id,
            pSample: ManuallyDrop::new(sample),
            pEvents: ManuallyDrop::new(None),
            dwStatus: 0,
        };
        let mut status = 0;
        let result = t.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
        let sample = ManuallyDrop::take(&mut out.pSample);
        drop(ManuallyDrop::take(&mut out.pEvents));
        result?;
        Ok(
            if out.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
                == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
            {
                None
            } else {
                sample
            },
        )
    }
}
fn alignment(n: u32) -> windows::core::Result<u32> {
    n.max(16)
        .checked_next_power_of_two()
        .map(|n| n - 1)
        .ok_or_else(|| windows::core::Error::from_hresult(E_OUTOFMEMORY))
}
fn sample(data: &[u8], time: i64, duration: i64, align: u32, capacity: u32) -> Result<IMFSample> {
    unsafe {
        ensure!(
            data.len() <= MAX_MEDIA_BYTES && capacity as usize <= MAX_MEDIA_BYTES,
            "Sample allocation exceeds bound"
        );
        let b = MFCreateAlignedMemoryBuffer(capacity.max(data.len() as u32), alignment(align)?)?;
        {
            let lock = BufferLock::new(&b)?;
            ensure!(
                lock.capacity as usize >= data.len() && !lock.pointer.is_null(),
                "Media sample too small"
            );
            ptr::copy_nonoverlapping(data.as_ptr(), lock.pointer, data.len());
        }
        b.SetCurrentLength(data.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&b)?;
        s.SetSampleTime(time)?;
        s.SetSampleDuration(duration)?;
        Ok(s)
    }
}
fn bytes(s: &IMFSample) -> Result<Vec<u8>> {
    let b = unsafe { s.ConvertToContiguousBuffer() }?;
    let l = BufferLock::new(&b)?;
    ensure!(
        l.length <= l.capacity && l.length as usize <= MAX_MEDIA_BYTES && !l.pointer.is_null(),
        "Invalid media bytes"
    );
    Ok(unsafe { std::slice::from_raw_parts(l.pointer, l.length as usize) }.to_vec())
}
struct BufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    pointer: *mut u8,
    capacity: u32,
    length: u32,
}
impl<'a> BufferLock<'a> {
    fn new(buffer: &'a IMFMediaBuffer) -> windows::core::Result<Self> {
        let (mut pointer, mut capacity, mut length) = (ptr::null_mut(), 0, 0);
        unsafe {
            buffer.Lock(&mut pointer, Some(&mut capacity), Some(&mut length))?;
        }
        Ok(Self {
            buffer,
            pointer,
            capacity,
            length,
        })
    }
}
impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}
fn activations() -> Result<Vec<IMFActivate>> {
    unsafe {
        let (mut p, mut n) = (ptr::null_mut(), 0);
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &mut p,
            &mut n,
        )?;
        ensure!(n == 0 || !p.is_null(), "Null hardware MFT array");
        let mut result = Vec::new();
        for i in 0..n as usize {
            if let Some(a) = ptr::read(p.add(i)) {
                result.push(a)
            }
        }
        CoTaskMemFree(Some(p.cast()));
        Ok(result)
    }
}
pub fn nal_types(bytes: &[u8]) -> Vec<u8> {
    let mut v = vec![];
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i..i + 3] == [0, 0, 1] {
            v.push(bytes[i + 3] & 31);
        }
    }
    v
}

pub use crate::video_color::{from_nv12, to_nv12};
