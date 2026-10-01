//! A bounded synthetic NV12 -> hardware H.264 -> CPU-memory decode experiment.
//! This does not exercise WGC, GPU texture sharing, networking, or presentation.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    mem::ManuallyDrop,
    path::Path,
    ptr, thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::E_NOTIMPL,
        Media::MediaFoundation::*,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
    },
    core::{Error as WinError, GUID, Interface},
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const FPS: u32 = 30;
const NV12_BYTES: u32 = WIDTH * HEIGHT * 3 / 2;
const TOTAL_BUDGET: Duration = Duration::from_secs(45);
const CANDIDATE_BUDGET: Duration = Duration::from_secs(12);
const DRAIN_BUDGET: Duration = Duration::from_secs(5);
const DECODE_BUDGET: Duration = Duration::from_secs(10);

/// Creates a new output directory containing report.json and candidate bitstreams.
/// Drivers execute in this process: a wedged COM call requires an external process
/// deadline. Every polling loop and drain operation has its own deadline.
pub fn run(out: &Path, frames: u32) -> Result<()> {
    ensure!(
        (1..=600).contains(&frames),
        "frames must be between 1 and 600"
    );
    ensure!(
        !out.exists(),
        "Output directory already exists: {}",
        out.display()
    );
    fs::create_dir_all(out).context("create encoding experiment directory")?;
    let started = Instant::now();
    let mut report = json!({
        "experiment": "synthetic_cpu_nv12_hardware_h264",
        "width": WIDTH, "height": HEIGHT, "fps": FPS,
        "requested_input_frames": frames,
        "target_bitrate_bps": 1_000_000,
        "requested_h264_profile": "baseline (66)",
        "input_memory": "CPU system memory",
        "input_pattern": "changing luma gradient and moving square; NV12 4:2:0",
        "pacing": "submit on MFT NeedInput events; no real-time pacing",
        "software_encode_fallback": false,
        "scope": "Synthetic encoder feasibility only. Does not verify WGC input, zero-copy, network transmission, display latency or production throughput.",
        "timeouts_seconds": {"total": 45, "candidate": 12, "drain": 5, "decode": 10},
        "timeout_limit": "Deadlines cover application loops; an in-process driver COM call cannot be safely interrupted. Run the CLI with an external process deadline.",
        "candidates": [], "success": false,
        "decoder_verification": {"attempted": false, "verified": false},
    });

    let outcome = execute(out, frames, started + TOTAL_BUDGET, &mut report);
    if let Err(error) = &outcome {
        report["error"] = error_value(error);
    }
    report["elapsed_ms"] = json!(started.elapsed().as_millis());
    write_json(&out.join("report.json"), &report)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    outcome.with_context(|| {
        format!(
            "Encoding probe report: {}",
            out.join("report.json").display()
        )
    })
}

fn execute(out: &Path, frames: u32, deadline: Instant, report: &mut Value) -> Result<()> {
    // Reject an incompatible pre-existing apartment rather than pretending an STA
    // invocation validates the intended MTA hardware pipeline.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .context("CoInitializeEx(MTA)")?;
    let _com = ComScope;
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup")?;
    let mut mf = MfScope(true);

    let result = (|| -> Result<()> {
        let activations = enumerate_hardware()?;
        report["enumerated_hardware_mfts"] = json!(activations.count);
        for index in 0..activations.count.min(8) as usize {
            check_deadline(deadline, "overall encoding experiment")?;
            let Some(activation) = (unsafe { &*activations.pointer.add(index) }) else {
                report["candidates"].as_array_mut().unwrap().push(json!({
                    "index": index, "error": "Null IMFActivate entry", "success": false
                }));
                continue;
            };
            let mut candidate = activation_info(index, activation);
            candidate["input_frames_submitted"] = json!(0);
            candidate["output_samples"] = json!(0);
            candidate["output_bytes"] = json!(0);
            candidate["drain_complete"] = json!(false);
            let mut packets = Vec::new();
            let candidate_started = Instant::now();
            eprintln!(
                "hardware H264 candidate {index}: {}",
                candidate["friendly_name"]
            );
            let attempt = encode_candidate(
                activation,
                frames,
                deadline.min(candidate_started + CANDIDATE_BUDGET),
                &mut packets,
                &mut candidate,
            );
            candidate["elapsed_ms"] = json!(candidate_started.elapsed().as_millis());
            candidate["success"] = json!(attempt.is_ok());
            if let Err(error) = &attempt {
                candidate["error"] = error_value(error);
            }
            // Preserve bytes even from failed or timed-out attempts. The sample
            // boundary sidecar distinguishes emitted samples from decoded frames.
            save_packets(out, index, &packets, &mut candidate)?;
            if let Ok(encoded_type) = attempt {
                report["selected_encoder"] = candidate.clone();
                report["success"] = json!(true);
                let mut decoded = json!({
                    "attempted": true, "verified": false,
                    "decoder": "CMSH264DecoderMFT",
                    "path": "system-memory NV12; no D3D device manager",
                    "input_samples": 0, "decoded_frames": 0,
                });
                let decode_started = Instant::now();
                let decode = verify_decode(
                    &encoded_type,
                    &packets,
                    frames,
                    deadline.min(decode_started + DECODE_BUDGET),
                    &mut decoded,
                );
                decoded["elapsed_ms"] = json!(decode_started.elapsed().as_millis());
                match decode {
                    Ok(()) => decoded["verified"] = json!(true),
                    Err(error) => decoded["error"] = error_value(&error),
                }
                report["decoder_verification"] = decoded;
                report["candidates"].as_array_mut().unwrap().push(candidate);
                return Ok(());
            }
            report["candidates"].as_array_mut().unwrap().push(candidate);
        }
        bail!("No enumerated hardware encoder completed this CPU NV12 experiment")
    })();
    // The closure has released activation arrays, MFTs and samples first.
    if let Err(error) = mf.shutdown() {
        report["mf_shutdown_error"] = error_value(&error.into());
    }
    result
}

fn encode_candidate(
    activation: &IMFActivate,
    frames: u32,
    deadline: Instant,
    packets: &mut Vec<Packet>,
    report: &mut Value,
) -> Result<IMFMediaType> {
    let transform: IMFTransform = unsafe { activation.ActivateObject() }
        .context("IMFActivate::ActivateObject(IMFTransform)")?;
    let _shutdown = ActivationShutdown(activation.clone());
    let attributes = unsafe { transform.GetAttributes() }.context("encoder GetAttributes")?;
    let is_async =
        unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.context("read MF_TRANSFORM_ASYNC")?;
    report["async_mft"] = json!(is_async != 0);
    ensure!(
        is_async != 0,
        "Hardware MFT did not advertise the required async processing model"
    );
    unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
        .context("set MF_TRANSFORM_ASYNC_UNLOCK")?;
    let events: IMFMediaEventGenerator = transform.cast().context("IMFMediaEventGenerator")?;
    let (input_id, output_id) = stream_ids(&transform)?;
    report["input_stream_id"] = json!(input_id);
    report["output_stream_id"] = json!(output_id);

    let output_type = video_type(&MFVideoFormat_H264)?;
    unsafe {
        output_type.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000)?;
        output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?;
        transform
            .SetOutputType(output_id, &output_type, 0)
            .context("encoder SetOutputType(H264 320x240 30fps baseline)")?;
    }
    let input_type = video_type(&MFVideoFormat_NV12)?;
    unsafe {
        input_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, WIDTH)?;
        input_type.SetUINT32(&MF_MT_SAMPLE_SIZE, NV12_BYTES)?;
        input_type.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        input_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        transform
            .SetInputType(input_id, &input_type, 0)
            .context("encoder SetInputType(CPU NV12)")?;
    }
    let mut input_info = MFT_INPUT_STREAM_INFO::default();
    unsafe { transform.GetInputStreamInfo(input_id, &mut input_info) }
        .context("encoder GetInputStreamInfo")?;
    ensure!(
        input_info.cbSize <= 16 * 1024 * 1024,
        "Unreasonable encoder input buffer size"
    );
    report["input_buffer_alignment"] = json!(input_info.cbAlignment);
    report["input_minimum_bytes"] = json!(input_info.cbSize);
    unsafe {
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .context("encoder BEGIN_STREAMING")?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .context("encoder START_OF_STREAM")?;
    }
    let _end_stream = EndStreaming(transform.clone());
    let started = Instant::now();
    let mut submitted = 0;
    let mut drain_deadline = None;
    let mut event_count = 0_u64;
    let mut stream_changes = 0_u32;

    loop {
        check_deadline(deadline, "encoder event loop")?;
        if let Some(drain_deadline) = drain_deadline {
            check_deadline(drain_deadline, "encoder drain")?;
        }
        let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => event,
            Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(error) => return Err(error).context("encoder GetEvent(NO_WAIT)"),
        };
        event_count += 1;
        ensure!(
            event_count < 100_000,
            "Encoder event count exceeded safety bound"
        );
        report["event_count"] = json!(event_count);
        unsafe { event.GetStatus() }
            .context("encoder event GetStatus")?
            .ok()
            .context("encoder asynchronous event failure")?;
        let kind = unsafe { event.GetType() }.context("encoder event GetType")?;
        if kind == METransformNeedInput.0 as u32 {
            if submitted >= frames {
                // NeedInput events queued before END_OF_STREAM may still arrive.
                continue;
            }
            let pixels = nv12_frame(submitted);
            let sample = sample_from_bytes(
                &pixels,
                Some(frame_time(submitted)),
                Some(frame_time(submitted + 1) - frame_time(submitted)),
                input_info.cbAlignment,
                input_info.cbSize.max(NV12_BYTES),
            )?;
            if submitted == 0 {
                unsafe { sample.SetUINT32(&MFSampleExtension_Discontinuity, 1) }?;
            }
            unsafe { transform.ProcessInput(input_id, &sample, 0) }
                .context("encoder ProcessInput after NeedInput")?;
            submitted += 1;
            report["input_frames_submitted"] = json!(submitted);
            if submitted == frames {
                unsafe {
                    transform
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, input_id as usize)
                        .context("encoder END_OF_STREAM")?;
                    transform
                        .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                        .context("encoder DRAIN")?;
                }
                drain_deadline = Some(Instant::now() + DRAIN_BUDGET);
            }
        } else if kind == METransformHaveOutput.0 as u32 {
            loop {
                check_deadline(deadline, "encoder output")?;
                match take_output(&transform, output_id) {
                    Ok(Some(sample)) => {
                        let packet = packet_from_sample(&sample)?;
                        if !packet.bytes.is_empty() {
                            let bytes = report["output_bytes"].as_u64().unwrap_or(0)
                                + packet.bytes.len() as u64;
                            ensure!(
                                bytes <= 128 * 1024 * 1024,
                                "Encoded bytes exceeded safety bound"
                            );
                            packets.push(packet);
                            report["output_samples"] = json!(packets.len());
                            report["output_bytes"] = json!(bytes);
                            if packets.len() == 1 {
                                report["first_output_elapsed_ms"] =
                                    json!(started.elapsed().as_millis());
                            }
                        }
                        break;
                    }
                    Ok(None) => break,
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        stream_changes += 1;
                        ensure!(
                            stream_changes <= 4,
                            "Too many encoder output format changes"
                        );
                        select_output_type(&transform, output_id, &MFVideoFormat_H264)?;
                        report["output_format_changes"] = json!(stream_changes);
                        // The HaveOutput event has not yet yielded its sample.
                    }
                    Err(error) => {
                        return Err(error).context("encoder ProcessOutput after HaveOutput");
                    }
                }
            }
        } else if kind == METransformDrainComplete.0 as u32 {
            ensure!(
                drain_deadline.is_some(),
                "Unexpected DrainComplete before DRAIN"
            );
            report["drain_complete"] = json!(true);
            break;
        } else {
            report["last_other_event_type"] = json!(kind);
        }
    }
    ensure!(submitted == frames, "Not all input frames were submitted");
    ensure!(
        !packets.is_empty(),
        "Encoder drained without producing a sample"
    );
    let current_type = unsafe { transform.GetOutputCurrentType(output_id) }
        .context("encoder GetOutputCurrentType")?;
    report["negotiated_output"] = media_type_info(&current_type);
    report["sequence_header_bytes"] =
        json!(unsafe { current_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok() });
    report["all_packets_have_annex_b_prefix"] = json!(packets.iter().all(|p| annex_b(&p.bytes)));
    report["completion_hresult"] = json!("0x00000000");
    Ok(current_type)
}

fn verify_decode(
    encoded_type: &IMFMediaType,
    packets: &[Packet],
    expected_frames: u32,
    deadline: Instant,
    report: &mut Value,
) -> Result<()> {
    check_deadline(deadline, "decoder startup")?;
    let decoder: IMFTransform =
        unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(CMSH264DecoderMFT)")?;
    let attributes = unsafe { decoder.GetAttributes() }.context("decoder GetAttributes")?;
    unsafe { attributes.SetUINT32(&CODECAPI_AVDecVideoAcceleration_H264, 0) }
        .context("disable decoder H264 hardware acceleration")?;
    report["hardware_acceleration_disabled"] = json!(true);
    let (input_id, output_id) = stream_ids(&decoder)?;
    unsafe { decoder.SetInputType(input_id, encoded_type, 0) }
        .context("decoder SetInputType(H264)")?;
    select_output_type(&decoder, output_id, &MFVideoFormat_NV12)?;
    unsafe {
        decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
    }
    let _end_stream = EndStreaming(decoder.clone());
    let mut state = DecodeState::default();
    for (index, packet) in packets.iter().enumerate() {
        check_deadline(deadline, "decoder input loop")?;
        let sample = sample_from_bytes(
            &packet.bytes,
            packet.time,
            packet.duration,
            16,
            packet.bytes.len() as u32,
        )?;
        if packet.clean_point {
            unsafe { sample.SetUINT32(&MFSampleExtension_CleanPoint, 1) }?;
        }
        if index == 0 {
            unsafe { sample.SetUINT32(&MFSampleExtension_Discontinuity, 1) }?;
        }
        let input = unsafe { decoder.ProcessInput(input_id, &sample, 0) };
        if let Err(error) = input {
            if error.code() != MF_E_NOTACCEPTING {
                return Err(error).context("decoder ProcessInput");
            }
            drain_decoder_output(&decoder, output_id, deadline, &mut state, report)?;
            unsafe { decoder.ProcessInput(input_id, &sample, 0) }
                .context("decoder ProcessInput retry after output")?;
        }
        report["input_samples"] = json!(index + 1);
        drain_decoder_output(&decoder, output_id, deadline, &mut state, report)?;
    }
    unsafe {
        decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, input_id as usize)?;
        decoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
    }
    drain_decoder_output(&decoder, output_id, deadline, &mut state, report)?;
    report["drain_complete"] = json!(true);
    report["distinct_luma_hashes"] = json!(state.hashes.len());
    report["output_type"] = media_type_info(
        &unsafe { decoder.GetOutputCurrentType(output_id) }
            .context("decoder current output type")?,
    );
    ensure!(
        state.frames == expected_frames,
        "Decoded {} frames; expected {expected_frames}",
        state.frames
    );
    ensure!(
        expected_frames == 1 || state.hashes.len() > 1,
        "Decoded animation did not change"
    );
    report["completion_hresult"] = json!("0x00000000");
    Ok(())
}

#[derive(Default)]
struct DecodeState {
    frames: u32,
    hashes: BTreeSet<u64>,
    format_changes: u32,
}

fn drain_decoder_output(
    decoder: &IMFTransform,
    output_id: u32,
    deadline: Instant,
    state: &mut DecodeState,
    report: &mut Value,
) -> Result<()> {
    loop {
        check_deadline(deadline, "decoder output/drain")?;
        match take_output(decoder, output_id) {
            Ok(Some(sample)) => {
                let pixels = bytes_from_sample(&sample)?;
                ensure!(!pixels.is_empty(), "Empty decoded sample");
                // Hash only active luma pixels, excluding uninitialized row padding.
                let media_type = unsafe { decoder.GetOutputCurrentType(output_id) }?;
                let size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }?;
                let width = (size >> 32) as usize;
                let height = (size as u32) as usize;
                ensure!(
                    width == WIDTH as usize && height == HEIGHT as usize,
                    "Unexpected decoded dimensions {width}x{height}"
                );
                let stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                    .unwrap_or(width as u32) as usize;
                ensure!(
                    stride >= width && pixels.len() >= stride * height,
                    "Decoded luma buffer smaller than its layout"
                );
                let mut hash = 0xcbf29ce484222325_u64;
                for y in 0..height {
                    for byte in &pixels[y * stride..y * stride + width] {
                        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
                    }
                }
                state.hashes.insert(hash);
                state.frames += 1;
                ensure!(state.frames <= 1200, "Decoder output exceeded safety bound");
                report["decoded_frames"] = json!(state.frames);
                report["distinct_luma_hashes"] = json!(state.hashes.len());
            }
            Ok(None) => {}
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                state.format_changes += 1;
                ensure!(state.format_changes <= 8, "Too many decoder format changes");
                select_output_type(decoder, output_id, &MFVideoFormat_NV12)?;
                report["output_format_changes"] = json!(state.format_changes);
            }
            Err(error) => return Err(error).context("decoder ProcessOutput"),
        }
    }
}

fn take_output(
    transform: &IMFTransform,
    stream_id: u32,
) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let info = transform.GetOutputStreamInfo(stream_id)?;
        let supplies_samples = info.dwFlags
            & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32)
            != 0;
        let sample = if supplies_samples {
            None
        } else {
            // Our fixed 320x240 experiment has no legitimate 16 MiB frame.
            if info.cbSize > 16 * 1024 * 1024 {
                return Err(WinError::from_hresult(
                    windows::Win32::Foundation::E_OUTOFMEMORY,
                ));
            }
            let sample = MFCreateSample()?;
            let buffer = MFCreateAlignedMemoryBuffer(
                info.cbSize.max(NV12_BYTES),
                alignment_mask(info.cbAlignment)?,
            )?;
            sample.AddBuffer(&buffer)?;
            Some(sample)
        };
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: stream_id,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0;
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
        // These are explicit COM-owned fields, not automatic Rust drops. Release
        // both even when ProcessOutput returns a failure or format change.
        let sample = ManuallyDrop::take(&mut output.pSample);
        let events = ManuallyDrop::take(&mut output.pEvents);
        drop(events);
        result?;
        if output.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
            == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
        {
            Ok(None)
        } else {
            Ok(sample)
        }
    }
}

fn select_output_type(transform: &IMFTransform, output_id: u32, subtype: &GUID) -> Result<()> {
    for index in 0..64 {
        let candidate = unsafe { transform.GetOutputAvailableType(output_id, index) }
            .context("GetOutputAvailableType")?;
        if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }? == *subtype {
            unsafe { transform.SetOutputType(output_id, &candidate, 0) }
                .context("SetOutputType(available type)")?;
            return Ok(());
        }
    }
    bail!("No requested output subtype among first 64 output types")
}

fn video_type(subtype: &GUID) -> Result<IMFMediaType> {
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media_type.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(WIDTH) << 32) | u64::from(HEIGHT),
        )?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1_u64 << 32) | 1)?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(media_type)
    }
}

fn stream_ids(transform: &IMFTransform) -> Result<(u32, u32)> {
    let (mut inputs, mut outputs) = (0, 0);
    unsafe { transform.GetStreamCount(&mut inputs, &mut outputs) }.context("GetStreamCount")?;
    ensure!(
        inputs == 1 && outputs == 1,
        "Probe requires one input and one output, got {inputs}/{outputs}"
    );
    let (mut input_ids, mut output_ids) = ([0], [0]);
    if let Err(error) = unsafe { transform.GetStreamIDs(&mut input_ids, &mut output_ids) }
        && error.code() != E_NOTIMPL
    {
        return Err(error).context("GetStreamIDs");
    }
    Ok((input_ids[0], output_ids[0]))
}

fn sample_from_bytes(
    bytes: &[u8],
    time: Option<i64>,
    duration: Option<i64>,
    alignment: u32,
    capacity: u32,
) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateAlignedMemoryBuffer(
            capacity.max(bytes.len() as u32),
            alignment_mask(alignment)?,
        )?;
        {
            let locked = BufferLock::new(&buffer)?;
            ensure!(
                locked.capacity as usize >= bytes.len(),
                "Buffer capacity smaller than sample"
            );
            ptr::copy_nonoverlapping(bytes.as_ptr(), locked.pointer, bytes.len());
        }
        buffer.SetCurrentLength(bytes.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        if let Some(time) = time {
            sample.SetSampleTime(time)?;
        }
        if let Some(duration) = duration {
            sample.SetSampleDuration(duration)?;
        }
        Ok(sample)
    }
}

// MFT reports a byte alignment; MFCreateAlignedMemoryBuffer expects alignment-1.
// Round up defensively and use at least 16-byte alignment for CPU media samples.
fn alignment_mask(alignment: u32) -> windows::core::Result<u32> {
    alignment
        .max(16)
        .checked_next_power_of_two()
        .map(|bytes| bytes - 1)
        .ok_or_else(|| WinError::from_hresult(windows::Win32::Foundation::E_INVALIDARG))
}

fn nv12_frame(index: u32) -> Vec<u8> {
    let mut frame = vec![128_u8; NV12_BYTES as usize];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let left = (index * 7) % (WIDTH - 48);
            let top = (index * 3) % (HEIGHT - 48);
            let inside = x >= left && x < left + 48 && y >= top && y < top + 48;
            frame[(y * WIDTH + x) as usize] = if inside {
                235
            } else {
                16 + (((x / 2 + y / 3 + index * 5) % 180) as u8)
            };
        }
    }
    for y in 0..HEIGHT / 2 {
        for x in (0..WIDTH).step_by(2) {
            let offset = (WIDTH * HEIGHT + y * WIDTH + x) as usize;
            frame[offset] = 96 + ((index * 2 + x / 8) % 64) as u8;
            frame[offset + 1] = 96 + ((index * 3 + y / 4) % 64) as u8;
        }
    }
    frame
}

fn frame_time(index: u32) -> i64 {
    i64::from(index) * 10_000_000 / i64::from(FPS)
}

struct Packet {
    bytes: Vec<u8>,
    time: Option<i64>,
    duration: Option<i64>,
    clean_point: bool,
}

fn packet_from_sample(sample: &IMFSample) -> Result<Packet> {
    Ok(Packet {
        bytes: bytes_from_sample(sample)?,
        time: unsafe { sample.GetSampleTime() }.ok(),
        duration: unsafe { sample.GetSampleDuration() }.ok(),
        clean_point: unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0,
    })
}

fn bytes_from_sample(sample: &IMFSample) -> Result<Vec<u8>> {
    let buffer =
        unsafe { sample.ConvertToContiguousBuffer() }.context("ConvertToContiguousBuffer")?;
    let locked = BufferLock::new(&buffer)?;
    ensure!(
        locked.length <= locked.capacity,
        "Invalid media buffer length"
    );
    if locked.length == 0 {
        return Ok(Vec::new());
    }
    ensure!(!locked.pointer.is_null(), "Null media buffer");
    Ok(unsafe { std::slice::from_raw_parts(locked.pointer, locked.length as usize) }.to_vec())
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
        unsafe { buffer.Lock(&mut pointer, Some(&mut capacity), Some(&mut length)) }?;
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
        let _ = unsafe { self.buffer.Unlock() };
    }
}

fn enumerate_hardware() -> Result<ActivationArray> {
    let mut activations = ActivationArray {
        pointer: ptr::null_mut(),
        count: 0,
    };
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output_type),
            &mut activations.pointer,
            &mut activations.count,
        )
    }
    .context("MFTEnumEx(HARDWARE H264)")?;
    ensure!(
        activations.count == 0 || !activations.pointer.is_null(),
        "Null MFT enumeration array"
    );
    Ok(activations)
}

fn activation_info(index: usize, activation: &IMFActivate) -> Value {
    json!({
        "index": index,
        "friendly_name": string_attribute(activation, &MFT_FRIENDLY_NAME_Attribute).ok(),
        "hardware_url": string_attribute(activation, &MFT_ENUM_HARDWARE_URL_Attribute).ok(),
        "transform_clsid": unsafe { activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.ok().map(|id| format!("{id:?}")),
    })
}

fn string_attribute(attributes: &IMFAttributes, key: &GUID) -> windows::core::Result<String> {
    unsafe {
        let length = attributes.GetStringLength(key)?;
        let mut buffer = vec![0_u16; length as usize + 1];
        let mut written = 0;
        attributes.GetString(key, &mut buffer, Some(&mut written))?;
        Ok(String::from_utf16_lossy(&buffer[..written as usize]))
    }
}

fn media_type_info(media_type: &IMFMediaType) -> Value {
    unsafe {
        let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE).ok();
        let rate = media_type.GetUINT64(&MF_MT_FRAME_RATE).ok();
        json!({
            "subtype": media_type.GetGUID(&MF_MT_SUBTYPE).ok().map(|id| format!("{id:?}")),
            "width": size.map(|v| (v >> 32) as u32), "height": size.map(|v| v as u32),
            "fps_numerator": rate.map(|v| (v >> 32) as u32), "fps_denominator": rate.map(|v| v as u32),
            "h264_profile": media_type.GetUINT32(&MF_MT_MPEG2_PROFILE).ok(),
            "bitrate": media_type.GetUINT32(&MF_MT_AVG_BITRATE).ok(),
            "stride": media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok(),
        })
    }
}

fn save_packets(out: &Path, index: usize, packets: &[Packet], report: &mut Value) -> Result<()> {
    let bitstream_name = format!("candidate-{index}.h264");
    let samples_name = format!("candidate-{index}-samples.json");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out.join(&bitstream_name))?;
    let mut writer = BufWriter::new(file);
    let mut offset = 0_usize;
    let mut samples = Vec::new();
    for (sample_index, packet) in packets.iter().enumerate() {
        writer.write_all(&packet.bytes)?;
        samples.push(json!({
            "index": sample_index, "offset": offset, "bytes": packet.bytes.len(),
            "time_100ns": packet.time, "duration_100ns": packet.duration,
            "clean_point": packet.clean_point, "annex_b_prefix": annex_b(&packet.bytes),
        }));
        offset += packet.bytes.len();
    }
    writer.flush()?;
    write_json(&out.join(&samples_name), &json!(samples))?;
    report["bitstream_file"] = json!(bitstream_name);
    report["sample_boundaries_file"] = json!(samples_name);
    Ok(())
}

fn annex_b(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0, 0, 1]) || bytes.starts_with(&[0, 0, 0, 1])
}
fn check_deadline(deadline: Instant, stage: &str) -> Result<()> {
    if Instant::now() >= deadline {
        bail!("Timeout while waiting for {stage}");
    }
    Ok(())
}
fn error_value(error: &anyhow::Error) -> Value {
    let hresult = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<WinError>())
        .map(|error| format!("0x{:08X}", error.code().0 as u32));
    json!({"message": format!("{error:#}"), "hresult": hresult})
}
fn write_json(path: &Path, value: &Value) -> Result<()> {
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

struct ActivationArray {
    pointer: *mut Option<IMFActivate>,
    count: u32,
}
impl Drop for ActivationArray {
    fn drop(&mut self) {
        if !self.pointer.is_null() {
            unsafe {
                for index in 0..self.count as usize {
                    ptr::drop_in_place(self.pointer.add(index));
                }
                CoTaskMemFree(Some(self.pointer.cast()));
            }
        }
    }
}
struct ActivationShutdown(IMFActivate);
impl Drop for ActivationShutdown {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ShutdownObject() };
    }
}
struct EndStreaming(IMFTransform);
impl Drop for EndStreaming {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        let _ = unsafe { self.0.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    }
}
struct MfScope(bool);
impl MfScope {
    fn shutdown(&mut self) -> windows::core::Result<()> {
        if std::mem::replace(&mut self.0, false) {
            unsafe { MFShutdown() }
        } else {
            Ok(())
        }
    }
}
impl Drop for MfScope {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
struct ComScope;
impl Drop for ComScope {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
