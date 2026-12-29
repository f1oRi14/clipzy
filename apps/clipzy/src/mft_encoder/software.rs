//! The encoder that comes with Windows and runs on the processor.

use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::slice;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE, MFMediaType_Video,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_INPUT_STREAM_INFO, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::media_types::{
    commit_h264_output_type, create_h264_output_type, create_nv12_input_type,
};
use super::samples::{
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG, create_output_sample, read_output_sample,
};
use super::{EncodedPacket, HNS_PER_SECOND};

use crate::encoded_segment::H264Format;

pub(super) struct MftH264Encoder {
    pub(super) transform: IMFTransform,
    pub(super) format: H264Format,
    pub(super) input_stream_flags: u32,
    pub(super) output_info: MFT_OUTPUT_STREAM_INFO,
}

impl MftH264Encoder {
    pub(super) fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop_seconds: u32,
    ) -> Result<Self, String> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let output_type = create_h264_output_type(width, height, fps, bitrate, gop_seconds, 66)?;
        let input_type = create_nv12_input_type(width, height, fps)?;

        // Encoders on the graphics card work through events and are handled in`nhardware.rs`.
        let software_flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );
        let transform = try_activate_encoder(
            software_flags,
            &input_info,
            &output_info,
            &output_type,
            &input_type,
        )
        .map_err(|error| {
            format!(
                "No compatible synchronous H.264 Media Foundation encoder is available: {error}"
            )
        })?;
        tracing::info!(
            backend = "synchronous Media Foundation software MFT",
            "Software encoder ready"
        );
        Self::finish_setup(transform, width, height, fps, bitrate)
    }

    fn finish_setup(
        transform: IMFTransform,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        let current_type = unsafe { transform.GetOutputCurrentType(0) }.map_err(|error| {
            format!("H.264 MFT did not expose its negotiated output type: {error}")
        })?;
        let sequence_len = unsafe { current_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }
            .map_err(|error| format!("H.264 MFT did not provide SPS/PPS sequence data: {error}"))?
            as usize;
        if sequence_len == 0 || sequence_len > 1024 * 1024 {
            return Err(format!(
                "H.264 MFT returned an invalid SPS/PPS sequence-header size: {sequence_len}"
            ));
        }
        let mut sequence_header = vec![0u8; sequence_len];
        unsafe { current_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut sequence_header, None) }
            .map_err(|error| format!("Could not read H.264 SPS/PPS sequence data: {error}"))?;
        let profile = unsafe { current_type.GetUINT32(&MF_MT_MPEG2_PROFILE) }.unwrap_or(0);
        let level = unsafe { current_type.GetUINT32(&MF_MT_MPEG2_LEVEL) }.unwrap_or(0);
        let format = H264Format {
            width,
            height,
            frame_rate: fps,
            bitrate,
            profile,
            level,
            sequence_header,
        };
        let mut input_stream_info: MFT_INPUT_STREAM_INFO = unsafe { std::mem::zeroed() };
        let input_stream_flags =
            match unsafe { transform.GetInputStreamInfo(0, &mut input_stream_info) } {
                Ok(()) => input_stream_info.dwFlags,
                Err(error) => {
                    // Input reuse is only an optimization. If the synchronous MFT
                    // does not expose its ownership flags, preserve fresh samples.
                    tracing::warn!(
                        %error,
                        "Could not ask the software encoder about its input buffers"
                    );
                    0
                }
            };
        let output_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|error| format!("Could not inspect H.264 MFT output stream: {error}"))?;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
            .map_err(|error| format!("Could not begin H.264 MFT streaming: {error}"))?;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }
            .map_err(|error| format!("Could not start H.264 MFT stream: {error}"))?;

        Ok(Self {
            transform,
            format,
            input_stream_flags,
            output_info,
        })
    }

    pub(super) fn drain_output(&self) -> Result<Vec<EncodedPacket>, String> {
        let mut packets = Vec::new();
        loop {
            let sample_to_provide =
                if self.output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG != 0 {
                    None
                } else {
                    Some(create_output_sample(self.output_info.cbSize.max(1))?)
                };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample_to_provide),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, slice::from_mut(&mut output), &mut status)
            };
            let sample = unsafe { ManuallyDrop::take(&mut output.pSample) };
            let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
            drop(events);

            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        let frame_duration =
                            HNS_PER_SECOND / i64::from(self.format.frame_rate.max(1));
                        if let Some(packet) = read_output_sample(&sample, frame_duration)? {
                            packets.push(EncodedPacket { sample: packet });
                        }
                    }
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(error) => return Err(format!("H.264 MFT ProcessOutput failed: {error}")),
            }
        }
        Ok(packets)
    }
}

pub(super) fn try_activate_encoder(
    flags: MFT_ENUM_FLAG,
    input_type: &MFT_REGISTER_TYPE_INFO,
    output_type: &MFT_REGISTER_TYPE_INFO,
    h264_type: &IMFMediaType,
    nv12_type: &IMFMediaType,
) -> Result<IMFTransform, String> {
    let mut activations: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(input_type as *const MFT_REGISTER_TYPE_INFO),
            Some(output_type as *const MFT_REGISTER_TYPE_INFO),
            &mut activations,
            &mut count,
        )
    }
    .map_err(|error| format!("Could not enumerate compatible H.264 encoders: {error}"))?;

    if activations.is_null() || count == 0 {
        if !activations.is_null() {
            unsafe { CoTaskMemFree(Some(activations.cast())) };
        }
        return Err("Windows did not register a matching H.264 encoder MFT".to_owned());
    }

    let slots = unsafe { slice::from_raw_parts_mut(activations, count as usize) };
    let candidates: Vec<IMFActivate> = slots
        .iter()
        .filter_map(|slot| slot.as_ref().cloned())
        .collect();
    for slot in slots.iter_mut() {
        let _ = slot.take();
    }
    unsafe { CoTaskMemFree(Some(activations.cast())) };

    let mut last_error = "No registered H.264 encoder could be activated".to_owned();
    for activation in candidates {
        let transform = match unsafe { activation.ActivateObject::<IMFTransform>() } {
            Ok(transform) => transform,
            Err(error) => {
                last_error = format!("Could not activate an H.264 encoder MFT: {error}");
                continue;
            }
        };
        if let Err(error) = commit_h264_output_type(&transform, h264_type) {
            last_error = format!("H.264 MFT rejected the requested output type: {error}");
            continue;
        }
        if let Err(error) = unsafe { transform.SetInputType(0, nv12_type, 0) } {
            last_error = format!("H.264 MFT rejected NV12 input: {error}");
            continue;
        }
        return Ok(transform);
    }
    Err(last_error)
}
