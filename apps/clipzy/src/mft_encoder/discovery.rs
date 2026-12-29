//! Finds the H.264 encoders that Windows offers on this PC.

use std::ptr::null_mut;
use std::slice;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
    MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::MfRuntime;

/// Encoders on the graphics card work through events; the software one does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EncoderCandidateKind {
    HardwareAsync,
    SoftwareAsync,
    SoftwareSync,
}

impl EncoderCandidateKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::HardwareAsync => "hardware MFT (asynchronous)",
            Self::SoftwareAsync => "software MFT (asynchronous)",
            Self::SoftwareSync => "software MFT (synchronous)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HardwareVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

impl HardwareVendor {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Other => "otro fabricante",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct EncoderCandidate {
    pub(super) name: String,
    pub(super) kind: EncoderCandidateKind,
    pub(super) input_format: &'static str,
    pub(super) vendor: Option<HardwareVendor>,
    pub(super) vendor_id: Option<String>,
}

pub(super) fn classify_hardware_vendor(vendor_id: &str) -> HardwareVendor {
    let value = vendor_id.trim().to_ascii_uppercase();
    if value.contains("VEN_10DE") || value == "10DE" {
        HardwareVendor::Nvidia
    } else if value.contains("VEN_1002")
        || value.contains("VEN_1022")
        || value == "1002"
        || value == "1022"
    {
        HardwareVendor::Amd
    } else if value.contains("VEN_8086") || value == "8086" {
        HardwareVendor::Intel
    } else {
        HardwareVendor::Other
    }
}

pub(super) unsafe fn read_activation_string(
    activation: &IMFActivate,
    key: &windows::core::GUID,
) -> Option<String> {
    let length = unsafe { activation.GetStringLength(key) }.ok()?;
    // Avoid allocating from a malformed or unexpectedly large driver string.
    if length > 8_192 {
        return None;
    }
    let mut buffer = vec![0u16; length as usize + 1];
    let mut actual_length = 0u32;
    unsafe { activation.GetString(key, &mut buffer, Some(&mut actual_length)) }.ok()?;
    let actual_length = usize::try_from(actual_length).ok()?;
    if actual_length > length as usize {
        return None;
    }
    Some(
        String::from_utf16_lossy(&buffer[..actual_length])
            .trim()
            .to_owned(),
    )
}

pub(super) fn enumerate_h264_mfts(
    flags: MFT_ENUM_FLAG,
    kind: EncoderCandidateKind,
    input_subtype: &windows::core::GUID,
    input_format: &'static str,
) -> Result<Vec<EncoderCandidate>, String> {
    let input_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: *input_subtype,
    };
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };

    let mut activations: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input_type as *const MFT_REGISTER_TYPE_INFO),
            Some(&output_type as *const MFT_REGISTER_TYPE_INFO),
            &mut activations,
            &mut count,
        )
    }
    .map_err(|error| format!("Could not enumerate {} H.264 MFTs: {error}", kind.label()))?;

    if count == 0 {
        if !activations.is_null() {
            unsafe { CoTaskMemFree(Some(activations.cast())) };
        }
        return Ok(Vec::new());
    }
    if activations.is_null() {
        return Err(format!(
            "Windows returned {count} {} activations with a null array",
            kind.label()
        ));
    }

    let slots = unsafe { slice::from_raw_parts_mut(activations, count as usize) };
    let mut candidates = Vec::with_capacity(count as usize);
    for (index, slot) in slots.iter().enumerate() {
        let Some(activation) = slot.as_ref() else {
            continue;
        };
        let name = unsafe { read_activation_string(activation, &MFT_FRIENDLY_NAME_Attribute) }
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("Unnamed H.264 encoder {} #{}", kind.label(), index + 1));
        let vendor_id = if kind == EncoderCandidateKind::HardwareAsync {
            unsafe { read_activation_string(activation, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute) }
                .filter(|value| !value.is_empty())
        } else {
            None
        };
        let vendor = vendor_id.as_deref().map(classify_hardware_vendor);
        candidates.push(EncoderCandidate {
            name,
            kind,
            input_format,
            vendor,
            vendor_id,
        });
    }

    // MFTEnumEx allocates one CoTaskMem array containing COM interface
    // pointers. Release each interface before freeing the containing array.
    for slot in slots.iter_mut() {
        let _ = slot.take();
    }
    unsafe { CoTaskMemFree(Some(activations.cast())) };
    Ok(candidates)
}

pub(super) fn discover_h264_encoder_candidates() -> Result<Vec<EncoderCandidate>, String> {
    let mut candidates = Vec::new();

    // Some encoders only list one of the two formats.
    for (subtype, label) in [
        (&MFVideoFormat_RGB32, "RGB32"),
        (&MFVideoFormat_NV12, "NV12"),
    ] {
        candidates.extend(enumerate_h264_mfts(
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            EncoderCandidateKind::HardwareAsync,
            subtype,
            label,
        )?);
    }

    // The current software fallback worker submits NV12.
    candidates.extend(enumerate_h264_mfts(
        MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        EncoderCandidateKind::SoftwareAsync,
        &MFVideoFormat_NV12,
        "NV12",
    )?);
    candidates.extend(enumerate_h264_mfts(
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        EncoderCandidateKind::SoftwareSync,
        &MFVideoFormat_NV12,
        "NV12",
    )?);

    Ok(candidates)
}

/// Text for `--compatibility-report`: the encoders of this PC and the graphics
/// card that captures. It only lists them; the log says which one is used.
pub fn encoder_inventory_report() -> Result<String, String> {
    let _runtime = MfRuntime::start()?;
    let candidates = discover_h264_encoder_candidates()?;
    let mut report = String::from("CLIPZY HARDWARE COMPATIBILITY REPORT\n\n");
    report.push_str(&crate::hardware_diagnostics::environment_report());
    report.push_str("D3D11 capture device and adapter:\n");
    report.push_str(&crate::hardware_diagnostics::selected_capture_device_report());
    report.push_str("\nMedia Foundation H.264 encoder inventory (hardware: RGB32 and NV12; software: NV12):\n\n");

    let hardware_rgb32: Vec<_> = candidates
        .iter()
        .filter(|candidate| {
            candidate.kind == EncoderCandidateKind::HardwareAsync
                && candidate.input_format == "RGB32"
        })
        .collect();
    let hardware_nv12: Vec<_> = candidates
        .iter()
        .filter(|candidate| {
            candidate.kind == EncoderCandidateKind::HardwareAsync
                && candidate.input_format == "NV12"
        })
        .collect();
    let software_async: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.kind == EncoderCandidateKind::SoftwareAsync)
        .collect();
    let software_sync: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.kind == EncoderCandidateKind::SoftwareSync)
        .collect();

    report.push_str(&format!(
        "Hardware H.264 MFTs advertising RGB32 input: {}\n",
        hardware_rgb32.len()
    ));
    if hardware_rgb32.is_empty() {
        report.push_str("  No hardware MFT advertised RGB32 → H.264.\n");
    }
    for candidate in &hardware_rgb32 {
        let vendor = candidate
            .vendor
            .map(HardwareVendor::label)
            .unwrap_or("fabricante no identificado");
        let vendor_id = candidate
            .vendor_id
            .as_deref()
            .unwrap_or("vendor ID no informado");
        report.push_str(&format!(
            "  • {} — {} ({})\n",
            candidate.name, vendor, vendor_id
        ));
    }

    report.push_str(&format!(
        "\nHardware H.264 MFTs advertising NV12 input: {}\n",
        hardware_nv12.len()
    ));
    if hardware_nv12.is_empty() {
        report.push_str("  No hardware MFT advertised NV12 → H.264.\n");
    }
    for candidate in &hardware_nv12 {
        let vendor = candidate
            .vendor
            .map(HardwareVendor::label)
            .unwrap_or("fabricante no identificado");
        let vendor_id = candidate
            .vendor_id
            .as_deref()
            .unwrap_or("vendor ID no informado");
        report.push_str(&format!(
            "  • {} — {} ({})\n",
            candidate.name, vendor, vendor_id
        ));
    }

    report.push_str(&format!(
        "\nSoftware asynchronous H.264 MFTs: {}\n",
        software_async.len()
    ));
    for candidate in software_async {
        report.push_str(&format!("  • {}\n", candidate.name));
    }

    report.push_str(&format!(
        "\nSoftware synchronous H.264 MFTs: {}\n",
        software_sync.len()
    ));
    if software_sync.is_empty() {
        report.push_str("  WARNING: no synchronous software H.264 MFT was exposed; the CPU fallback may be unavailable on this Windows installation.\n");
    }
    for candidate in software_sync {
        report.push_str(&format!("  • {}\n", candidate.name));
    }

    report.push_str(
        "\nHow to interpret this report:\n\
         - Hardware entries are candidates Windows registers for the reported input format → H.264; their presence does not prove activation or GPU-surface acceptance.\n\
         - The live WGC session log is authoritative for the encoder and capture route actually selected.\n\
         - GPU-surface support must be verified by the live session or the dedicated WGC GPU-surface probe.\n\
         - Software synchronous H.264 is the CPU fallback; performance depends on the CPU, resolution, and system load.\n\
         - This report covers Media Foundation MFTs, not direct NVENC, AMF, or other native vendor APIs.\n\
         - A successful WARP report on a PC with a physical GPU does not prove operation on a truly GPU-less PC.",
    );
    Ok(report)
}

pub(super) struct HardwareActivationCandidate {
    pub(super) activation: IMFActivate,
    pub(super) name: String,
    pub(super) vendor_id: Option<String>,
}

pub(super) fn enumerate_hardware_activation_candidates(
    input_subtype: &windows::core::GUID,
) -> Result<Vec<HardwareActivationCandidate>, String> {
    let input_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: *input_subtype,
    };
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activations: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input_type as *const MFT_REGISTER_TYPE_INFO),
            Some(&output_type as *const MFT_REGISTER_TYPE_INFO),
            &mut activations,
            &mut count,
        )
    }
    .map_err(|error| format!("Could not enumerate hardware H.264 MFTs: {error}"))?;

    if count == 0 {
        if !activations.is_null() {
            unsafe { CoTaskMemFree(Some(activations.cast())) };
        }
        return Ok(Vec::new());
    }
    if activations.is_null() {
        return Err(format!(
            "Windows reported {count} hardware H.264 MFTs but returned a null activation array"
        ));
    }

    let slots = unsafe { slice::from_raw_parts_mut(activations, count as usize) };
    let mut candidates = Vec::with_capacity(count as usize);
    for (index, slot) in slots.iter().enumerate() {
        let Some(activation) = slot.as_ref() else {
            continue;
        };
        let name = unsafe { read_activation_string(activation, &MFT_FRIENDLY_NAME_Attribute) }
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("Unnamed hardware H.264 encoder #{}", index + 1));
        let vendor_id =
            unsafe { read_activation_string(activation, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute) }
                .filter(|value| !value.is_empty());
        candidates.push(HardwareActivationCandidate {
            activation: activation.clone(),
            name,
            vendor_id,
        });
    }
    for slot in slots.iter_mut() {
        let _ = slot.take();
    }
    unsafe { CoTaskMemFree(Some(activations.cast())) };

    // Keep the order of Windows, without favoring a brand.
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::{HardwareVendor, classify_hardware_vendor};

    #[test]
    fn recognizes_nvidia_vendor_id() {
        assert_eq!(classify_hardware_vendor("VEN_10DE"), HardwareVendor::Nvidia);
    }

    #[test]
    fn recognizes_amd_vendor_ids() {
        assert_eq!(classify_hardware_vendor("VEN_1002"), HardwareVendor::Amd);
        assert_eq!(
            classify_hardware_vendor("VEN_1022&DEV_15D8"),
            HardwareVendor::Amd
        );
    }

    #[test]
    fn recognizes_intel_vendor_id() {
        assert_eq!(
            classify_hardware_vendor("VEN_8086&DEV_46A6"),
            HardwareVendor::Intel
        );
    }

    #[test]
    fn leaves_unknown_and_empty_vendor_ids_unclassified() {
        assert_eq!(classify_hardware_vendor("VEN_1414"), HardwareVendor::Other);
        assert_eq!(classify_hardware_vendor(""), HardwareVendor::Other);
    }
}
