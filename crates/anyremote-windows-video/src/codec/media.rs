//! MF allocation, shutdown, and sample ownership helpers.
use super::Failure;
use anyhow::{Context, Result, ensure};
use std::{marker::PhantomData, mem::ManuallyDrop, ptr, rc::Rc};
use windows::{
    Win32::{
        Foundation::E_NOTIMPL,
        Media::MediaFoundation::*,
        System::{Com::*, Variant::VARIANT},
    },
    core::{GUID, Interface},
};

pub(super) struct Runtime(PhantomData<Rc<()>>);
impl Runtime {
    pub(super) fn new() -> Result<Rc<Self>> {
        // SAFETY: Balances this thread's COM initialization, including S_FALSE.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        // SAFETY: Starts MF outside any MF worker callback.
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            // SAFETY: Undo the successful initialization on this same thread.
            unsafe {
                CoUninitialize();
            }
            return Err(error.into());
        }
        Ok(Rc::new(Self(PhantomData)))
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: The thread-bound last runtime owner outlives all its MF objects.
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

pub(super) fn media_type(subtype: &GUID, size: [u32; 2], rate: [u32; 2]) -> Result<IMFMediaType> {
    // SAFETY: All attributes are value parameters on a newly allocated media type.
    unsafe {
        let value = MFCreateMediaType()?;
        value.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        value.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        value.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(size[0]) << 32) | u64::from(size[1]),
        )?;
        value.SetUINT64(
            &MF_MT_FRAME_RATE,
            (u64::from(rate[0]) << 32) | u64::from(rate[1]),
        )?;
        value.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        value.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        value.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        value.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(value)
    }
}
pub(super) fn stream_ids(transform: &IMFTransform) -> Result<(u32, u32)> {
    let (mut input_count, mut output_count) = (0, 0);
    // SAFETY: Both output pointers refer to initialized live variables.
    unsafe {
        transform.GetStreamCount(&mut input_count, &mut output_count)?;
    }
    ensure!(
        input_count == 1 && output_count == 1,
        Failure::Protocol("codec must expose one input and one output")
    );
    let (mut input, mut output) = ([0], [0]);
    // SAFETY: Arrays match the queried stream counts.
    if let Err(error) = unsafe { transform.GetStreamIDs(&mut input, &mut output) }
        && error.code() != E_NOTIMPL
    {
        return Err(error.into());
    }
    Ok((input[0], output[0]))
}
pub(super) fn set(transform: &IMFTransform, key: &GUID, value: VARIANT) -> Result<()> {
    // SAFETY: The codec synchronously reads the valid GUID and VARIANT.
    unsafe {
        transform
            .cast::<ICodecAPI>()?
            .SetValue(key, &value)
            .with_context(|| format!("set codec property {key:?}"))?;
    }
    Ok(())
}
pub(super) fn alignment(bytes: u32) -> Result<u32> {
    Ok(bytes
        .max(16)
        .checked_next_power_of_two()
        .context("sample alignment overflow")?
        - 1)
}
pub(super) fn input_sample(
    transform: &IMFTransform,
    id: u32,
    data: &[u8],
    time: i64,
    duration: i64,
    limit: usize,
    tracked: bool,
) -> Result<IMFSample> {
    let mut info = MFT_INPUT_STREAM_INFO::default();
    // SAFETY: The input stream is negotiated and info is writable.
    unsafe { transform.GetInputStreamInfo(id, &mut info)? };
    let length = u32::try_from(data.len()).context("sample exceeds MF's u32 length")?;
    let capacity = info.cbSize.max(length);
    ensure!(
        capacity as usize <= limit,
        Failure::Protocol("input sample exceeds allocation limit")
    );
    // SAFETY: Checked buffer sizes and valid synchronous COM value arguments.
    unsafe {
        let buffer = MFCreateAlignedMemoryBuffer(capacity, alignment(info.cbAlignment)?)?;
        {
            let lock = BufferLock::new(&buffer)?;
            ensure!(
                lock.capacity as usize >= data.len() && !lock.pointer.is_null(),
                Failure::Protocol("input media buffer too small")
            );
            ptr::copy_nonoverlapping(data.as_ptr(), lock.pointer, data.len());
        }
        buffer.SetCurrentLength(length)?;
        let sample = if tracked {
            MFCreateTrackedSample()?.cast::<IMFSample>()?
        } else {
            MFCreateSample()?
        };
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}
pub(super) fn output_sample(
    transform: &IMFTransform,
    id: u32,
    limit: usize,
) -> Result<Option<IMFSample>> {
    // SAFETY: MFT output structs are initialized; all returned COM ownership is
    // extracted from ManuallyDrop even when ProcessOutput fails.
    unsafe {
        let info = transform.GetOutputStreamInfo(id)?;
        let supplied = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        let sample = if supplied {
            None
        } else {
            ensure!(
                info.cbSize as usize <= limit,
                Failure::Protocol("output sample exceeds allocation limit")
            );
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateAlignedMemoryBuffer(
                info.cbSize.max(1),
                alignment(info.cbAlignment)?,
            )?)?;
            Some(sample)
        };
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: id,
            pSample: ManuallyDrop::new(sample),
            pEvents: ManuallyDrop::new(None),
            dwStatus: 0,
        };
        let mut status = 0;
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
        let sample = ManuallyDrop::take(&mut output.pSample);
        drop(ManuallyDrop::take(&mut output.pEvents));
        result?;
        ensure!(
            output.dwStatus & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32 == 0,
            Failure::Protocol("codec split a frame across multiple outputs")
        );
        ensure!(
            status & MFT_PROCESS_OUTPUT_STATUS_NEW_STREAMS.0 as u32 == 0,
            Failure::Protocol("codec added an unexpected output stream")
        );
        if output.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
            == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
        {
            Ok(None)
        } else {
            Ok(sample)
        }
    }
}
pub(super) fn bytes(sample: &IMFSample, limit: usize) -> Result<Vec<u8>> {
    // SAFETY: Query before ConvertToContiguousBuffer can allocate a combined copy.
    let length = unsafe { sample.GetTotalLength()? } as usize;
    ensure!(
        length <= limit,
        Failure::Protocol("media sample exceeds allocation limit")
    );
    // SAFETY: The live sample retains every source buffer during conversion.
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    let lock = BufferLock::new(&buffer)?;
    ensure!(
        lock.length <= lock.capacity && lock.length as usize <= limit && !lock.pointer.is_null(),
        Failure::Protocol("invalid media output length")
    );
    // SAFETY: Lock succeeds, bounds are checked, and copying finishes before Unlock.
    Ok(unsafe { std::slice::from_raw_parts(lock.pointer, lock.length as usize) }.to_vec())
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
        // SAFETY: Output pointers are live and the guard balances a successful Lock.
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
        // SAFETY: This guard uniquely balances its successful media-buffer Lock.
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}
pub(super) fn codec_subtype(codec: crate::VideoCodec) -> &'static GUID {
    match codec {
        crate::VideoCodec::H264 => &MFVideoFormat_H264,
        crate::VideoCodec::Hevc => &MFVideoFormat_HEVC,
    }
}

pub(super) fn activations(
    device: Option<&std::sync::Arc<anyremote_windows_graphics::Device>>,
    codec: crate::VideoCodec,
) -> Result<Vec<IMFActivate>> {
    let (mut pointer, mut count) = (ptr::null_mut(), 0);
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: *codec_subtype(codec),
    };
    // SAFETY: Valid query/output pointers. The task-allocated array is freed after
    // its owned activation references have been moved into the result vector.
    let mut result = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &mut pointer,
            &mut count,
        )?;
        ensure!(
            count == 0 || !pointer.is_null(),
            Failure::Protocol("null hardware activation array")
        );
        let mut result = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            if let Some(activation) = ptr::read(pointer.add(index)) {
                result.push(activation);
            }
        }
        CoTaskMemFree(Some(pointer.cast()));
        result
    };

    if let Some(vendor_token) = device.and_then(|d| adapter_vendor_token(d)) {
        result.sort_by_key(|act| usize::from(!activation_matches_vendor(act, vendor_token)));
    }
    Ok(result)
}

pub(super) fn decoder_activations(
    device: Option<&std::sync::Arc<anyremote_windows_graphics::Device>>,
    codec: crate::VideoCodec,
) -> Result<Vec<IMFActivate>> {
    let (mut pointer, mut count) = (ptr::null_mut(), 0);
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: *codec_subtype(codec),
    };
    // SAFETY: Valid query/output pointers. Microsoft's HEVC Video Extension MFT
    // registers as SYNCMFT/ASYNCMFT and negotiates D3D11/DXVA hardware decoding
    // via `MFT_MESSAGE_SET_D3D_MANAGER`, whereas some OEM drivers register as
    // HARDWARE; include all three with Windows' merit sorting.
    let mut result = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut pointer,
            &mut count,
        )?;
        ensure!(
            count == 0 || !pointer.is_null(),
            Failure::Protocol("null decoder activation array")
        );
        let mut result = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            if let Some(activation) = ptr::read(pointer.add(index)) {
                result.push(activation);
            }
        }
        CoTaskMemFree(Some(pointer.cast()));
        result
    };

    if let Some(vendor_token) = device.and_then(|d| adapter_vendor_token(d)) {
        result.sort_by_key(|act| usize::from(!activation_matches_vendor(act, vendor_token)));
    }
    Ok(result)
}

fn adapter_vendor_token(device: &anyremote_windows_graphics::Device) -> Option<&'static str> {
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    let dxgi: IDXGIDevice = device.raw().cast().ok()?;
    // SAFETY: Read-only adapter descriptor query on a live DXGI device.
    let vendor_id = unsafe { dxgi.GetAdapter().ok()?.GetDesc().ok()?.VendorId };
    match vendor_id {
        0x10DE => Some("nvidia"),
        0x8086 => Some("intel"),
        0x1002 | 0x1022 => Some("amd"),
        0x5143 | 0x4D4F => Some("qualcomm"),
        _ => None,
    }
}

fn activation_matches_vendor(activation: &IMFActivate, vendor_token: &str) -> bool {
    // SAFETY: Read-only friendly-name attribute query with bounded buffer size.
    let name = unsafe {
        let Ok(len) = activation.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) else {
            return false;
        };
        let Some(cap) = usize::try_from(len).ok().and_then(|n| n.checked_add(1)) else {
            return false;
        };
        let mut buf = vec![0u16; cap];
        if activation
            .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
            .is_err()
        {
            return false;
        }
        String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase()
    };
    name.contains(vendor_token) || (vendor_token == "amd" && name.contains("advanced micro"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NalSummary {
    pub has_picture: bool,
    pub is_keyframe: bool,
    pub has_recovery_headers: bool,
}

/// Fast zero-allocation Annex B NAL header scan for H.264 and HEVC.
pub(crate) fn scan_nals(codec: crate::VideoCodec, bytes: &[u8]) -> Result<NalSummary> {
    match codec {
        crate::VideoCodec::H264 => {
            let mut has_non_idr = false;
            let mut has_idr = false;
            let mut has_sps = false;
            let mut has_pps = false;
            let mut zeros = 0u8;
            let mut index = 0;
            while index < bytes.len() {
                match bytes[index] {
                    0 => zeros = zeros.saturating_add(1),
                    1 if zeros >= 2 => {
                        zeros = 0;
                        if let Some(&nal) = bytes.get(index + 1) {
                            ensure!(
                                nal & 0x80 == 0,
                                Failure::Protocol("invalid H.264 forbidden bit")
                            );
                            match nal & 31 {
                                1 => has_non_idr = true,
                                5 => has_idr = true,
                                7 => has_sps = true,
                                8 => has_pps = true,
                                _ => {}
                            }
                            index += 1;
                        }
                    }
                    _ => zeros = 0,
                }
                index += 1;
            }
            Ok(NalSummary {
                has_picture: has_non_idr || has_idr,
                is_keyframe: has_idr,
                has_recovery_headers: has_sps && has_pps,
            })
        }
        crate::VideoCodec::Hevc => {
            let mut has_non_irap = false;
            let mut has_irap = false;
            let mut has_vps = false;
            let mut has_sps = false;
            let mut has_pps = false;
            let mut zeros = 0u8;
            let mut index = 0;
            while index < bytes.len() {
                match bytes[index] {
                    0 => zeros = zeros.saturating_add(1),
                    1 if zeros >= 2 => {
                        zeros = 0;
                        if let Some(&b0) = bytes.get(index + 1) {
                            ensure!(
                                bytes.get(index + 2).is_some(),
                                Failure::Protocol("truncated HEVC NAL header")
                            );
                            ensure!(
                                b0 & 0x80 == 0,
                                Failure::Protocol("invalid HEVC forbidden bit")
                            );
                            match (b0 >> 1) & 0x3F {
                                0..=9 => has_non_irap = true,
                                16..=21 => has_irap = true,
                                32 => has_vps = true,
                                33 => has_sps = true,
                                34 => has_pps = true,
                                _ => {}
                            }
                            index += 2;
                        }
                    }
                    _ => zeros = 0,
                }
                index += 1;
            }
            Ok(NalSummary {
                has_picture: has_non_irap || has_irap,
                is_keyframe: has_irap,
                has_recovery_headers: has_vps && has_sps && has_pps,
            })
        }
    }
}

#[cfg(test)]
pub(crate) fn nal_types(bytes: &[u8]) -> Vec<u8> {
    bytes
        .windows(4)
        .filter(|value| value[..3] == [0, 0, 1])
        .map(|value| value[3] & 31)
        .collect()
}
