//! Moves images into Media Foundation samples and encoded video out of them.

use std::ptr::null_mut;
use std::slice;

use rayon::prelude::*;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFSample, MFCreateDXGISurfaceBuffer, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateTrackedSample, MFSampleExtension_CleanPoint,
};
use windows::core::IUnknown;
use windows_core::Interface;

use super::RawFrame;
use super::hardware::{HardwareInputFormat, HeldSampleRelease};

use crate::encoded_segment::H264Sample;

pub(super) const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG: u32 = 0x0000_0100;

pub(super) const MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG: u32 = 0x0000_0200;

pub(super) const MFT_INPUT_STREAM_WHOLE_SAMPLES_FLAG: u32 = 0x0000_0001;

pub(super) const MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG: u32 = 0x0000_0008;

pub(super) const MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG: u32 = 0x0000_0100;

/// Whether the encoder promises not to keep the input buffer, so one can be used
/// for every image.
pub(super) fn mft_allows_reusable_input_sample(
    input_stream_flags: u32,
    output_stream_flags: u32,
) -> bool {
    let input_does_not_addref = input_stream_flags & MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG != 0;
    let input_does_not_hold_buffers = input_stream_flags & MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG == 0;
    let output_sample_contract = output_stream_flags
        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG)
        != 0;

    input_does_not_addref && input_does_not_hold_buffers && output_sample_contract
}

/// `release` is told when the last user of the sample lets go of it.
pub(super) fn create_gpu_nv12_input_sample_from_texture(
    texture: &ID3D11Texture2D,
    sample_time_100ns: i64,
    sample_duration_100ns: i64,
    release: Option<HeldSampleRelease>,
) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
    let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
        .map_err(|error| format!("MFCreateDXGISurfaceBuffer rejected NV12 texture: {error}"))?;
    let sample = match release {
        None => unsafe { MFCreateSample() }
            .map_err(|error| format!("MFCreateSample failed for GPU surface input: {error}"))?,
        Some(release) => {
            let release: IMFAsyncCallback = release.into();
            unsafe {
                MFCreateTrackedSample().and_then(|tracked| {
                    tracked.SetAllocator(&release, None::<&IUnknown>)?;
                    tracked.cast::<IMFSample>()
                })
            }
            .map_err(|error| format!("could not create a tracked GPU input sample: {error}"))?
        }
    };
    unsafe { sample.AddBuffer(&buffer) }
        .map_err(|error| format!("could not attach DXGI surface buffer to sample: {error}"))?;
    unsafe { sample.SetSampleTime(sample_time_100ns) }
        .map_err(|error| format!("could not set GPU sample timestamp: {error}"))?;
    unsafe { sample.SetSampleDuration(sample_duration_100ns) }
        .map_err(|error| format!("could not set GPU sample duration: {error}"))?;
    // The buffer keeps the texture alive while the encoder uses it.
    Ok(sample)
}

pub(super) fn create_rgb32_input_sample(
    frame: &RawFrame,
) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| "RGB32 input row size overflow".to_owned())?;
    let required_source = (frame.row_pitch as usize)
        .checked_mul(height)
        .ok_or_else(|| "RGB32 source frame size overflow".to_owned())?;
    let output_bytes = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "RGB32 input sample size overflow".to_owned())?;
    if width == 0 || height == 0 || (frame.row_pitch as usize) < row_bytes {
        return Err("Captured BGRA frame has invalid RGB32 dimensions or row pitch".to_owned());
    }
    if frame.bgra.len() < required_source {
        return Err(format!(
            "Captured BGRA frame is truncated: {} bytes received, at least {required_source} required",
            frame.bgra.len()
        ));
    }
    if output_bytes > u32::MAX as usize {
        return Err("RGB32 input frame exceeds the Media Foundation buffer limit".to_owned());
    }

    let sample = unsafe { MFCreateSample() }
        .map_err(|error| format!("Could not create RGB32 input sample: {error}"))?;
    let buffer = unsafe { MFCreateMemoryBuffer(output_bytes as u32) }
        .map_err(|error| format!("Could not allocate RGB32 input buffer: {error}"))?;
    let mut destination = null_mut();
    unsafe { buffer.Lock(&mut destination, None, None) }
        .map_err(|error| format!("Could not lock RGB32 input buffer: {error}"))?;
    let copy_result = if destination.is_null() {
        Err("Media Foundation returned a null RGB32 input buffer pointer".to_owned())
    } else {
        let destination_slice =
            unsafe { slice::from_raw_parts_mut(destination.cast::<u8>(), output_bytes) };
        copy_bgra_rows_to_rgb32(
            &frame.bgra,
            frame.row_pitch as usize,
            width,
            height,
            destination_slice,
        )
    };
    let unlock_result = unsafe { buffer.Unlock() };
    copy_result?;
    unlock_result.map_err(|error| format!("Could not unlock RGB32 input buffer: {error}"))?;
    unsafe { buffer.SetCurrentLength(output_bytes as u32) }
        .map_err(|error| format!("Could not set RGB32 input buffer length: {error}"))?;
    unsafe { sample.AddBuffer(&buffer) }
        .map_err(|error| format!("Could not attach RGB32 input buffer: {error}"))?;
    unsafe { sample.SetSampleTime(frame.timestamp_100ns) }
        .map_err(|error| format!("Could not set RGB32 sample timestamp: {error}"))?;
    unsafe { sample.SetSampleDuration(frame.duration_100ns.max(1)) }
        .map_err(|error| format!("Could not set RGB32 sample duration: {error}"))?;
    Ok(sample)
}

pub(super) fn copy_bgra_rows_to_rgb32(
    source: &[u8],
    source_pitch: usize,
    width: usize,
    height: usize,
    destination: &mut [u8],
) -> Result<(), String> {
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| "RGB32 input row size overflow".to_owned())?;
    let source_bytes = source_pitch
        .checked_mul(height)
        .ok_or_else(|| "RGB32 source frame size overflow".to_owned())?;
    let destination_bytes = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "RGB32 input sample size overflow".to_owned())?;
    if width == 0 || height == 0 || source_pitch < row_bytes {
        return Err("Captured BGRA frame has invalid RGB32 dimensions or row pitch".to_owned());
    }
    if source.len() < source_bytes {
        return Err(format!(
            "Captured BGRA frame is truncated: {} bytes received, at least {source_bytes} required",
            source.len()
        ));
    }
    if destination.len() < destination_bytes {
        return Err(format!(
            "RGB32 destination is too small: {} bytes available, {destination_bytes} required",
            destination.len()
        ));
    }
    if source_pitch == row_bytes {
        destination[..destination_bytes].copy_from_slice(&source[..source_bytes]);
        return Ok(());
    }
    for row in 0..height {
        let source_start = row * source_pitch;
        let destination_start = row * row_bytes;
        destination[destination_start..destination_start + row_bytes]
            .copy_from_slice(&source[source_start..source_start + row_bytes]);
    }
    Ok(())
}

/// One input buffer for every image. See `mft_allows_reusable_input_sample`.
pub(super) struct ReusableMftInputSample {
    pub(super) sample: windows::Win32::Media::MediaFoundation::IMFSample,
    buffer: windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    capacity: usize,
}

impl ReusableMftInputSample {
    pub(super) fn new(capacity: usize) -> Result<Self, String> {
        if capacity == 0 || capacity > u32::MAX as usize {
            return Err(format!(
                "Invalid reusable Media Foundation buffer size: {capacity}"
            ));
        }
        let sample = unsafe { MFCreateSample() }
            .map_err(|error| format!("could not create reusable MFT input sample: {error}"))?;
        let buffer = unsafe { MFCreateMemoryBuffer(capacity as u32) }
            .map_err(|error| format!("could not allocate reusable MFT input buffer: {error}"))?;
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|error| format!("could not attach reusable MFT input buffer: {error}"))?;
        Ok(Self {
            sample,
            buffer,
            capacity,
        })
    }

    pub(super) fn write<F>(
        &self,
        length: usize,
        time: i64,
        duration: i64,
        fill: F,
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String>
    where
        F: FnOnce(&mut [u8]) -> Result<(), String>,
    {
        if length > self.capacity {
            return Err(format!(
                "Reusable MFT input buffer is too small: {} bytes available, {length} required",
                self.capacity
            ));
        }
        let mut destination = null_mut();
        unsafe { self.buffer.Lock(&mut destination, None, None) }
            .map_err(|error| format!("could not lock reusable MFT input buffer: {error}"))?;
        let fill_result = if destination.is_null() {
            Err("Media Foundation returned a null reusable input buffer pointer".to_owned())
        } else {
            let destination = unsafe { slice::from_raw_parts_mut(destination, length) };
            fill(destination)
        };
        let unlock_result = unsafe { self.buffer.Unlock() }
            .map_err(|error| format!("could not unlock reusable MFT input buffer: {error}"));
        fill_result?;
        unlock_result?;
        unsafe { self.buffer.SetCurrentLength(length as u32) }
            .map_err(|error| format!("could not update reusable MFT input length: {error}"))?;
        unsafe { self.sample.SetSampleTime(time) }
            .map_err(|error| format!("could not update reusable MFT sample timestamp: {error}"))?;
        unsafe { self.sample.SetSampleDuration(duration.max(1)) }
            .map_err(|error| format!("could not update reusable MFT sample duration: {error}"))?;
        Ok(self.sample.clone())
    }

    pub(super) fn write_frame(
        &self,
        frame: &RawFrame,
        format: HardwareInputFormat,
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
        match format {
            HardwareInputFormat::Rgb32 => {
                let width = frame.width as usize;
                let height = frame.height as usize;
                let row_bytes = width
                    .checked_mul(4)
                    .ok_or_else(|| "RGB32 input row size overflow".to_owned())?;
                let length = row_bytes
                    .checked_mul(height)
                    .ok_or_else(|| "RGB32 input sample size overflow".to_owned())?;
                let required_source = (frame.row_pitch as usize)
                    .checked_mul(height)
                    .ok_or_else(|| "RGB32 source frame size overflow".to_owned())?;
                if width == 0
                    || height == 0
                    || (frame.row_pitch as usize) < row_bytes
                    || frame.bgra.len() < required_source
                {
                    return Err("Captured BGRA frame has invalid dimensions, pitch, or length for reusable RGB32 input".to_owned());
                }
                self.write(
                    length,
                    frame.timestamp_100ns,
                    frame.duration_100ns,
                    |destination| {
                        copy_bgra_rows_to_rgb32(
                            &frame.bgra,
                            frame.row_pitch as usize,
                            width,
                            height,
                            destination,
                        )
                    },
                )
            }
            HardwareInputFormat::Nv12 => {
                let length = nv12_output_size(frame.width, frame.height)?;
                self.write(
                    length,
                    frame.timestamp_100ns,
                    frame.duration_100ns,
                    |destination| {
                        // Copies the image if it is already NV12, or converts it.
                        bgra_to_nv12_into(frame, destination)
                    },
                )
            }
        }
    }
}

pub(super) fn create_nv12_input_sample_from_bgra(
    frame: &RawFrame,
) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
    let output_len = nv12_output_size(frame.width, frame.height)?;
    if output_len > u32::MAX as usize {
        return Err("NV12 input frame exceeds the Media Foundation buffer limit".to_owned());
    }

    let sample = unsafe { MFCreateSample() }
        .map_err(|error| format!("could not create NV12 input sample: {error}"))?;
    let buffer = unsafe { MFCreateMemoryBuffer(output_len as u32) }
        .map_err(|error| format!("could not allocate NV12 input buffer: {error}"))?;
    let mut destination = null_mut();
    unsafe { buffer.Lock(&mut destination, None, None) }
        .map_err(|error| format!("could not lock NV12 input buffer: {error}"))?;

    let conversion_result = if destination.is_null() {
        Err("Media Foundation returned a null NV12 input buffer pointer".to_owned())
    } else {
        let destination = unsafe { slice::from_raw_parts_mut(destination, output_len) };
        bgra_to_nv12_into(frame, destination)
    };
    let unlock_result = unsafe { buffer.Unlock() }
        .map_err(|error| format!("could not unlock NV12 input buffer: {error}"));
    conversion_result?;
    unlock_result?;

    unsafe { buffer.SetCurrentLength(output_len as u32) }
        .map_err(|error| format!("could not set NV12 input buffer length: {error}"))?;
    unsafe { sample.AddBuffer(&buffer) }
        .map_err(|error| format!("could not attach NV12 input buffer: {error}"))?;
    unsafe { sample.SetSampleTime(frame.timestamp_100ns) }
        .map_err(|error| format!("could not set NV12 sample timestamp: {error}"))?;
    unsafe { sample.SetSampleDuration(frame.duration_100ns.max(1)) }
        .map_err(|error| format!("could not set NV12 sample duration: {error}"))?;
    Ok(sample)
}

pub(super) fn create_output_sample(
    size: u32,
) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
    let sample = unsafe { MFCreateSample() }
        .map_err(|error| format!("Could not allocate H.264 output sample: {error}"))?;
    let buffer = unsafe { MFCreateMemoryBuffer(size) }
        .map_err(|error| format!("Could not allocate H.264 output media buffer: {error}"))?;
    unsafe { sample.AddBuffer(&buffer) }
        .map_err(|error| format!("Could not attach H.264 output media buffer: {error}"))?;
    Ok(sample)
}

pub(super) fn read_output_sample(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    fallback_duration: i64,
) -> Result<Option<H264Sample>, String> {
    let time = unsafe { sample.GetSampleTime() }
        .map_err(|error| format!("H.264 MFT output sample has no timestamp: {error}"))?;
    let duration = unsafe { sample.GetSampleDuration() }
        .unwrap_or(fallback_duration)
        .max(1);
    let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|error| format!("Could not access H.264 output sample bytes: {error}"))?;
    let current_length = unsafe { buffer.GetCurrentLength() }
        .map_err(|error| format!("Could not inspect H.264 output sample length: {error}"))?
        as usize;
    if current_length == 0 {
        return Ok(None);
    }
    let mut source = null_mut();
    unsafe { buffer.Lock(&mut source, None, None) }
        .map_err(|error| format!("Could not lock H.264 output sample: {error}"))?;
    let data = unsafe { slice::from_raw_parts(source, current_length) }.to_vec();
    unsafe { buffer.Unlock() }
        .map_err(|error| format!("Could not unlock H.264 output sample: {error}"))?;
    // Some encoders do not mark their keyframes. Look for them in the data, in both
    // formats that encoders use.
    let keyframe = clean_point || contains_idr_nal(&data);
    Ok(Some(H264Sample {
        pts_100ns: time,
        duration_100ns: duration,
        keyframe,
        data,
    }))
}

/// Whether the image can be decoded on its own. All its slices are of the same kind, so
/// the first one decides and the rest of the image is not read.
pub(super) fn contains_idr_nal(data: &[u8]) -> bool {
    let is_slice = |kind: &u8| matches!(kind, 1..=5);
    let first_slice = if has_length_prefixes(data) {
        length_prefixed_nals(data).find(is_slice)
    } else {
        // Annex B: each unit follows 00 00 01.
        data.windows(4)
            .filter(|window| window[..3] == [0, 0, 1])
            .map(|window| window[3] & 0x1f)
            .find(is_slice)
    };
    first_slice == Some(IDR_SLICE)
}

const IDR_SLICE: u8 = 5;

/// Whether the units have their length in front. Then they fill the data exactly.
fn has_length_prefixes(data: &[u8]) -> bool {
    let mut rest = data;
    while let Some((length, after)) = rest.split_first_chunk() {
        let length = u32::from_be_bytes(*length) as usize;
        match after.get(length..) {
            Some(next) if length > 0 => rest = next,
            _ => return false,
        }
    }
    rest.is_empty() && !data.is_empty()
}

fn length_prefixed_nals(data: &[u8]) -> impl Iterator<Item = u8> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let (length, after) = rest.split_first_chunk()?;
        let kind = after.first()? & 0x1f;
        rest = after.get(u32::from_be_bytes(*length) as usize..)?;
        Some(kind)
    })
}

pub(super) fn nv12_output_size(width: u32, height: u32) -> Result<usize, String> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err("Captured BGRA frame has invalid NV12 conversion dimensions".to_owned());
    }
    width
        .checked_mul(height)
        .and_then(|y_size| y_size.checked_add(y_size / 2))
        .ok_or_else(|| "NV12 output size overflow".to_owned())
}

#[cfg(test)]
pub(super) fn bgra_to_nv12(frame: &RawFrame) -> Result<Vec<u8>, String> {
    let output_len = nv12_output_size(frame.width, frame.height)?;
    let mut output = vec![0_u8; output_len];
    bgra_to_nv12_into(frame, &mut output)?;
    Ok(output)
}

/// Converts to BT.709 studio range, with the same result as the graphics card.
pub(super) fn bgra_to_nv12_into(frame: &RawFrame, output: &mut [u8]) -> Result<(), String> {
    let output_size = nv12_output_size(frame.width, frame.height)?;
    if output.len() < output_size {
        return Err(format!(
            "NV12 destination is too small: {} bytes available, {output_size} required",
            output.len()
        ));
    }
    if let Some(nv12) = &frame.nv12 {
        if nv12.len() < output_size {
            return Err(format!(
                "Preconverted NV12 frame is truncated: {} bytes received, at least {output_size} required",
                nv12.len()
            ));
        }
        output[..output_size].copy_from_slice(&nv12[..output_size]);
        return Ok(());
    }

    let width = frame.width as usize;
    let height = frame.height as usize;
    let pitch = frame.row_pitch as usize;
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || pitch < width * 4
    {
        return Err(
            "Captured BGRA frame has invalid NV12 conversion dimensions or row pitch".to_owned(),
        );
    }
    let expected_source = pitch
        .checked_mul(height)
        .ok_or_else(|| "Captured frame size overflow".to_owned())?;
    if frame.bgra.len() < expected_source {
        return Err(format!(
            "Captured BGRA frame is truncated: {} bytes received, at least {expected_source} required",
            frame.bgra.len()
        ));
    }
    let y_size = width
        .checked_mul(height)
        .ok_or_else(|| "NV12 output size overflow".to_owned())?;
    let (y_plane, uv_plane) = output[..output_size].split_at_mut(y_size);
    // Two separate parallel passes measured faster than a single combined one.
    const LUMA_ROWS_PER_TASK: usize = 16;
    const CHROMA_ROWS_PER_TASK: usize = LUMA_ROWS_PER_TASK / 2;
    rayon::join(
        || {
            y_plane
                .par_chunks_mut(width * LUMA_ROWS_PER_TASK)
                .enumerate()
                .for_each(|(band_index, y_band)| {
                    let first_row = band_index * LUMA_ROWS_PER_TASK;
                    for (band_row, row) in y_band.chunks_mut(width).enumerate() {
                        let row_index = first_row + band_row;
                        let source_row =
                            &frame.bgra[row_index * pitch..row_index * pitch + width * 4];
                        for (x, pixel) in source_row.as_chunks::<4>().0.iter().enumerate() {
                            let b = i32::from(pixel[0]);
                            let g = i32::from(pixel[1]);
                            let r = i32::from(pixel[2]);
                            let y_value = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                            row[x] = y_value.clamp(16, 235) as u8;
                        }
                    }
                });
        },
        || {
            uv_plane
                .par_chunks_mut(width * CHROMA_ROWS_PER_TASK)
                .enumerate()
                .for_each(|(band_index, uv_band)| {
                    let first_row = band_index * CHROMA_ROWS_PER_TASK;
                    for (band_row, row) in uv_band.chunks_mut(width).enumerate() {
                        let source_y = (first_row + band_row) * 2;
                        let top = &frame.bgra[source_y * pitch..source_y * pitch + width * 4];
                        let bottom =
                            &frame.bgra[(source_y + 1) * pitch..(source_y + 1) * pitch + width * 4];
                        for x in (0..width).step_by(2) {
                            let mut u_sum = 0_i32;
                            let mut v_sum = 0_i32;
                            for source_row in [top, bottom] {
                                for source_x in [x, x + 1] {
                                    let offset = source_x * 4;
                                    let b = i32::from(source_row[offset]);
                                    let g = i32::from(source_row[offset + 1]);
                                    let r = i32::from(source_row[offset + 2]);
                                    u_sum += ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
                                    v_sum += ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                                }
                            }
                            row[x] = (u_sum / 4).clamp(16, 240) as u8;
                            row[x + 1] = (v_sum / 4).clamp(16, 240) as u8;
                        }
                    }
                });
        },
    );

    Ok(())
}
