//! Settings that clipzy and an H.264 encoder agree on: size, quality, colors.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMFMediaType,
    IMFTransform, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MAX_KEYFRAME_SPACING, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MFCreateMediaType, MFMediaType_Video, MFNominalRange_16_235, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR,
};
use windows::Win32::System::Variant::VARIANT;
use windows_core::Interface;

use crate::encoded_segment::H264Format;
use crate::h264_sps::sps_forbids_picture_reordering;

pub(super) fn read_h264_format(
    transform: &IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<Option<H264Format>, String> {
    // Some hardware MFTs publish the sequence header only after the first
    // encoded output. Treat an absent header as "not ready" and retain the
    // encoded samples until the driver exposes it.
    let Ok(current_type) = (unsafe { transform.GetOutputCurrentType(0) }) else {
        return Ok(None);
    };
    let Ok(sequence_len) = (unsafe { current_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) })
    else {
        return Ok(None);
    };
    let sequence_len = sequence_len as usize;
    if sequence_len == 0 {
        return Ok(None);
    }
    if sequence_len > 1024 * 1024 {
        return Err(format!(
            "Hardware H.264 MFT returned an invalid SPS/PPS sequence-header size: {sequence_len}"
        ));
    }
    let mut sequence_header = vec![0u8; sequence_len];
    unsafe { current_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut sequence_header, None) }
        .map_err(|error| format!("Could not read hardware H.264 SPS/PPS sequence data: {error}"))?;
    let profile = unsafe { current_type.GetUINT32(&MF_MT_MPEG2_PROFILE) }.unwrap_or(0);
    let level = unsafe { current_type.GetUINT32(&MF_MT_MPEG2_LEVEL) }.unwrap_or(0);
    Ok(Some(H264Format {
        width,
        height,
        frame_rate: fps,
        bitrate,
        profile,
        level,
        sequence_header,
    }))
}

pub(super) fn create_h264_output_type(
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_seconds: u32,
    profile: u32,
) -> Result<IMFMediaType, String> {
    let media_type = unsafe { MFCreateMediaType() }
        .map_err(|error| format!("Could not create H.264 output media type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }
        .map_err(|error| format!("Could not set H.264 output major type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }
        .map_err(|error| format!("Could not set H.264 output subtype: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(width, height)) }
        .map_err(|error| format!("Could not set H.264 output dimensions: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1)) }
        .map_err(|error| format!("Could not set H.264 output frame rate: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1)) }
        .map_err(|error| format!("Could not set H.264 output pixel aspect ratio: {error}"))?;
    unsafe { media_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2) }
        .map_err(|error| format!("Could not set H.264 output interlace mode: {error}"))?;
    unsafe { media_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate) }
        .map_err(|error| format!("Could not set H.264 output bitrate: {error}"))?;
    // Hardware negotiation prefers High, then Main, then Baseline. The active
    // hardware path disables B pictures so output timestamps remain
    // monotonic and the GOP payload can be remuxed without DTS reconstruction.
    unsafe { media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile) }
        .map_err(|error| format!("Could not request H.264 profile {profile}: {error}"))?;
    // Maximum frames between keyframes; the encoder may emit clean points sooner.
    unsafe {
        media_type.SetUINT32(
            &MF_MT_MAX_KEYFRAME_SPACING,
            fps.saturating_mul(gop_seconds.max(1)),
        )
    }
    .map_err(|error| format!("Could not set the H.264 GOP/keyframe interval: {error}"))?;
    Ok(media_type)
}

/// Commits the output type with the BT.709 studio-range description, so the
/// stream tells players which conversion clipzy used. The description is
/// optional: an MFT that rejects it still encodes, and players then assume the
/// same standard for HD video.
pub(super) fn commit_h264_output_type(
    transform: &IMFTransform,
    output_type: &IMFMediaType,
) -> windows::core::Result<()> {
    let description = [
        (MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
        (MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
        (MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
        (MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
    ];
    for (key, value) in &description {
        unsafe { output_type.SetUINT32(key, *value as u32) }?;
    }
    unsafe { transform.SetOutputType(0, output_type, 0) }.or_else(|error| {
        tracing::debug!(%error, "The encoder did not accept the color description");
        for (key, _) in &description {
            unsafe { output_type.DeleteItem(key) }?;
        }
        unsafe { transform.SetOutputType(0, output_type, 0) }
    })
}

pub(super) fn h264_profile_label(profile: u32) -> &'static str {
    match profile {
        100 => "High",
        77 => "Main",
        66 => "Baseline",
        _ => "Unknown",
    }
}

/// Reads the profile reported by the transform's active output media type.
/// A requested Baseline type is not treated as a guarantee unless the MFT
/// reports that Baseline is actually active.
pub(super) fn negotiated_h264_output_profile(transform: &IMFTransform) -> Option<u32> {
    let current_type = unsafe { transform.GetOutputCurrentType(0) }.ok()?;
    unsafe { current_type.GetUINT32(&MF_MT_MPEG2_PROFILE) }.ok()
}

/// Set when an encoder failed after `avoid_constant_bitrate` changed it. From
/// then on this process leaves the driver's own setting.
pub(super) static KEEP_CONSTANT_BITRATE: AtomicBool = AtomicBool::new(false);

pub(super) static BITRATE_MODE_CHANGED: AtomicBool = AtomicBool::new(false);

pub(super) fn note_encoder_failure() {
    if BITRATE_MODE_CHANGED.load(Ordering::Relaxed)
        && !KEEP_CONSTANT_BITRATE.swap(true, Ordering::Relaxed)
    {
        tracing::warn!("Encoders keep their constant bitrate from now on");
    }
}

pub(super) fn read_codec_u32(codec_api: &ICodecAPI, property: &windows::core::GUID) -> Option<u32> {
    // SAFETY: plain query on a live encoder.
    let value = unsafe { codec_api.GetValue(property) }.ok()?;
    u32::try_from(&value).ok()
}

/// AMD's encoder starts with a constant bitrate: it pads every group of frames
/// to the same size, even when the screen does not move. A variable bitrate
/// keeps the quality of moving images and stops wasting memory and disk.
/// NVIDIA's does not pad, so it keeps its own setting.
pub(super) fn avoid_constant_bitrate(transform: &IMFTransform, bitrate: u32) {
    let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
        return;
    };
    if KEEP_CONSTANT_BITRATE.load(Ordering::Relaxed)
        || read_codec_u32(&codec_api, &CODECAPI_AVEncCommonRateControlMode)
            != Some(eAVEncCommonRateControlMode_CBR.0 as u32)
    {
        return;
    }
    let mode = VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
    // SAFETY: the values have the documented type and outlive the calls.
    let result = unsafe { codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &mode) };
    if let Err(error) = result {
        tracing::debug!(%error, "The encoder keeps its constant bitrate");
        return;
    }
    BITRATE_MODE_CHANGED.store(true, Ordering::Relaxed);
    for (property, value) in [
        (&CODECAPI_AVEncCommonMeanBitRate, bitrate),
        (&CODECAPI_AVEncCommonMaxBitRate, bitrate / 2 * 3),
    ] {
        // SAFETY: as above.
        if let Err(error) = unsafe { codec_api.SetValue(property, &VARIANT::from(value)) } {
            tracing::debug!(%error, value, "The encoder did not accept a bitrate limit");
        }
    }
}

/// Records what the encoder ended up using, as far as it tells.
pub(super) fn log_rate_control(transform: &IMFTransform) {
    let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
        return;
    };
    let read = |property| read_codec_u32(&codec_api, property);
    tracing::info!(
        rate_control_mode = ?read(&CODECAPI_AVEncCommonRateControlMode),
        mean_bitrate = ?read(&CODECAPI_AVEncCommonMeanBitRate),
        max_bitrate = ?read(&CODECAPI_AVEncCommonMaxBitRate),
        gop_frames = ?read(&CODECAPI_AVEncMPVGOPSize),
        constant_bitrate_avoided = BITRATE_MODE_CHANGED.load(Ordering::Relaxed)
            && !KEEP_CONSTANT_BITRATE.load(Ordering::Relaxed),
        "H.264 encoder rate control"
    );
}

/// Apply optional codec controls and read back the active B-picture setting.
/// Unsupported properties are left at the MFT defaults; they must never
/// prevent hardware fallback.
pub(super) fn configure_h264_codec_properties(transform: &IMFTransform, profile: u32) -> bool {
    let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
        tracing::debug!("The encoder has no extra settings");
        return false;
    };

    // B pictures are disabled: clipzy stores H.264 access units
    // in presentation order and does not reconstruct reordered DTS values.
    // SetValue returning S_OK is not enough: query the active value after the
    // media type is committed before treating FIFO output ordering as proven.
    if unsafe { codec_api.IsSupported(&CODECAPI_AVEncMPVDefaultBPictureCount) }.is_ok() {
        let no_b_frames = VARIANT::from(0_u32);
        if let Err(error) =
            unsafe { codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &no_b_frames) }
        {
            tracing::debug!(%error, "The encoder did not accept the order setting");
        }
    } else {
        tracing::debug!("The encoder has no order setting");
    }

    let no_b_frames_guaranteed =
        unsafe { codec_api.GetValue(&CODECAPI_AVEncMPVDefaultBPictureCount) }
            .is_ok_and(|count| u32::try_from(&count) == Ok(0) || i32::try_from(&count) == Ok(0));
    // CABAC is available from Main/High profiles and improves compression
    // efficiency without changing frame cadence or asking the encoder for a
    // slower high-complexity preset.
    if unsafe { codec_api.IsSupported(&CODECAPI_AVEncH264CABACEnable) }.is_ok() {
        let cabac_enabled = VARIANT::from(profile != 66);
        if let Err(error) =
            unsafe { codec_api.SetValue(&CODECAPI_AVEncH264CABACEnable, &cabac_enabled) }
        {
            tracing::debug!(%error, profile, "The encoder did not accept CABAC");
        }
    }
    no_b_frames_guaranteed
}

/// The H.264 Baseline profile does not permit B pictures. If a hardware MFT
/// does not expose a readable/configurable B-picture property, Baseline is the
/// standards-backed fallback that still permits FIFO input/output association.
///
/// For every other profile, the SPS published by the MFT may state that the
/// stream never reorders pictures. NVIDIA's MFT proves High this way: it accepts
/// the B-picture setting but does not implement reading it back.
pub(super) fn no_b_frames_are_guaranteed(
    active_profile: Option<u32>,
    property_confirmed_zero: bool,
    sps_forbids_reordering: bool,
) -> bool {
    property_confirmed_zero || active_profile == Some(66) || sps_forbids_reordering
}

/// Set when a stream's real SPS contradicted the one published during
/// negotiation. From then on this process uses only the other two guarantees.
pub(super) static NEGOTIATED_SPS_UNRELIABLE: AtomicBool = AtomicBool::new(false);

pub(super) fn negotiated_sps_forbids_reordering(transform: &IMFTransform) -> bool {
    !NEGOTIATED_SPS_UNRELIABLE.load(Ordering::Relaxed)
        && read_h264_format(transform, 0, 0, 0, 0)
            .ok()
            .flatten()
            .is_some_and(|format| sps_forbids_picture_reordering(&format.sequence_header))
}

/// Select the most efficient H.264 profile whose zero-B-picture behavior can
/// actually be guaranteed. High and Main are used only when ICodecAPI confirms
/// CODECAPI_AVEncMPVDefaultBPictureCount=0 or the published SPS forbids picture
/// reordering; otherwise continue to Baseline.
pub(super) fn set_h264_output_type_best_effort(
    transform: &IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_seconds: u32,
) -> Result<(u32, bool), String> {
    let mut failures = Vec::new();
    for profile in [100_u32, 77_u32, 66_u32] {
        let output_type =
            create_h264_output_type(width, height, fps, bitrate, gop_seconds, profile)?;
        // Some MFTs accept codec API controls only before SetOutputType, while
        // others reset their controls when the output media type is committed.
        // Re-apply and read the active value after the output type is committed;
        // only that post-negotiation query authorizes FIFO PTS reconciliation.
        let _no_b_frames_before_type = configure_h264_codec_properties(transform, profile);
        match commit_h264_output_type(transform, &output_type) {
            Ok(()) => {
                let property_confirmed_zero = configure_h264_codec_properties(transform, profile);
                let active_profile = negotiated_h264_output_profile(transform);
                let no_b_frames_guaranteed = no_b_frames_are_guaranteed(
                    active_profile,
                    property_confirmed_zero,
                    negotiated_sps_forbids_reordering(transform),
                );
                if no_b_frames_guaranteed {
                    let negotiated_profile = active_profile.unwrap_or(profile);
                    let guarantee_source = if property_confirmed_zero {
                        "ICodecAPI confirmed B-picture count 0"
                    } else if active_profile == Some(66) {
                        "Active H.264 Baseline profile forbids B pictures"
                    } else {
                        "Published H.264 SPS forbids picture reordering"
                    };
                    tracing::info!(
                        requested_profile = profile,
                        profile = negotiated_profile,
                        profile_name = h264_profile_label(negotiated_profile),
                        bitrate_bps = bitrate,
                        no_b_frames_guaranteed,
                        guarantee_source,
                        "Encoder profile"
                    );
                    return Ok((negotiated_profile, no_b_frames_guaranteed));
                }
                failures.push(format!(
                    "requested {} profile ({profile}) was accepted, but active profile {:?}, the MFT codec property, and the published SPS do not guarantee zero B pictures; trying the next profile",
                    h264_profile_label(profile),
                    active_profile.map(h264_profile_label)
                ));
            }
            Err(error) => failures.push(format!(
                "{} profile ({profile}) rejected: {error}",
                h264_profile_label(profile)
            )),
        }
    }
    Err(format!(
        "H.264 MFT could not negotiate an output profile with guaranteed zero B pictures: {}",
        failures.join("; ")
    ))
}

pub(super) fn create_rgb32_input_type(
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType, String> {
    let media_type = unsafe { MFCreateMediaType() }
        .map_err(|error| format!("Could not create RGB32 input media type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }
        .map_err(|error| format!("Could not set RGB32 input major type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32) }
        .map_err(|error| format!("Could not set RGB32 input subtype: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(width, height)) }
        .map_err(|error| format!("Could not set RGB32 input dimensions: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1)) }
        .map_err(|error| format!("Could not set RGB32 input frame rate: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1)) }
        .map_err(|error| format!("Could not set RGB32 input pixel aspect ratio: {error}"))?;
    unsafe { media_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2) }
        .map_err(|error| format!("Could not set RGB32 input interlace mode: {error}"))?;
    let stride = width
        .checked_mul(4)
        .ok_or_else(|| "RGB32 input stride overflow".to_owned())?;
    unsafe { media_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride) }
        .map_err(|error| format!("Could not set RGB32 input default stride: {error}"))?;
    Ok(media_type)
}

pub(super) fn create_nv12_input_type(
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType, String> {
    let media_type = unsafe { MFCreateMediaType() }
        .map_err(|error| format!("Could not create NV12 input media type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }
        .map_err(|error| format!("Could not set NV12 input major type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }
        .map_err(|error| format!("Could not set NV12 input subtype: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(width, height)) }
        .map_err(|error| format!("Could not set NV12 input dimensions: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1)) }
        .map_err(|error| format!("Could not set NV12 input frame rate: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1)) }
        .map_err(|error| format!("Could not set NV12 input pixel aspect ratio: {error}"))?;
    unsafe { media_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2) }
        .map_err(|error| format!("Could not set NV12 input interlace mode: {error}"))?;
    Ok(media_type)
}

pub(super) fn pack_ratio(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}
