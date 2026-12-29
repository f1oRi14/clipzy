//! Describes the PC for the log and for the hardware report.

use windows::Win32::Graphics::Direct3D11::{D3D11_CREATE_DEVICE_VIDEO_SUPPORT, ID3D11Device};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIDevice,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::core::{HSTRING, Interface, PCWSTR, w};
use windows_capture::d3d11::D3dDeviceType;

const MEBIBYTE: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D3d11AdapterInfo {
    pub adapter_name: String,
    pub vendor_name: &'static str,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsystem_id: u32,
    pub revision: u32,
    pub dedicated_video_memory_mib: u64,
    pub dedicated_system_memory_mib: u64,
    pub shared_system_memory_mib: u64,
    pub feature_level: u32,
    pub creation_flags: u32,
}

impl D3d11AdapterInfo {
    pub fn feature_level_name(&self) -> &'static str {
        feature_level_name(self.feature_level)
    }

    pub fn has_video_support_flag(&self) -> bool {
        self.creation_flags & D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 != 0
    }

    pub fn pci_ids(&self) -> String {
        format!("VEN_{:04X}&DEV_{:04X}", self.vendor_id, self.device_id)
    }

    pub fn report_lines(&self) -> String {
        format!(
            "Adapter: {}\n\
             GPU vendor: {}\n\
             PCI IDs: {} (SUBSYS_{:08X}, REV_{:02X})\n\
             Dedicated video memory: {} MiB\n\
             Dedicated system memory: {} MiB\n\
             Shared system memory: {} MiB\n\
             D3D feature level: {} (0x{:04X})\n\
             D3D11 VIDEO_SUPPORT flag: {}\n",
            self.adapter_name,
            self.vendor_name,
            self.pci_ids(),
            self.subsystem_id,
            self.revision,
            self.dedicated_video_memory_mib,
            self.dedicated_system_memory_mib,
            self.shared_system_memory_mib,
            self.feature_level_name(),
            self.feature_level,
            self.has_video_support_flag(),
        )
    }
}

const WINDOWS_VERSION_KEY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");

fn read_version_text(name: &str) -> Option<String> {
    let mut buffer = [0_u16; 128];
    let mut byte_len = size_of_val(&buffer) as u32;
    // SAFETY: `buffer` is writable for `byte_len` bytes and outlives the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            WINDOWS_VERSION_KEY,
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    status.ok().ok()?;
    let length = (byte_len as usize / size_of::<u16>()).min(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..length]);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn read_version_number(name: &str) -> Option<u32> {
    let mut value = 0_u32;
    let mut byte_len = size_of::<u32>() as u32;
    // SAFETY: `value` is writable for `byte_len` bytes and outlives the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            WINDOWS_VERSION_KEY,
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut byte_len),
        )
    };
    status.ok().ok()?;
    Some(value)
}

/// Describes the running Windows version from its build number. The registry
/// `ProductName` is not used: it still says "Windows 10" on many
/// Windows 11 installations.
pub fn windows_version() -> String {
    format_windows_version(
        read_version_text("CurrentBuildNumber").as_deref(),
        read_version_number("UBR"),
        read_version_text("DisplayVersion").as_deref(),
        read_version_text("EditionID").as_deref(),
    )
}

fn format_windows_version(
    build: Option<&str>,
    revision: Option<u32>,
    display_version: Option<&str>,
    edition: Option<&str>,
) -> String {
    let Some(build) = build else {
        return "unknown Windows version".to_owned();
    };
    let family = match build.parse::<u32>() {
        Ok(number) if number >= 22_000 => "Windows 11",
        Ok(number) if number >= 20_348 => "Windows Server 2022 family",
        Ok(_) => "Windows 10 or older",
        Err(_) => "Windows",
    };
    let revision = revision.map_or(String::new(), |value| format!(".{value}"));
    format!(
        "{family}, build {build}{revision}, version {}, edition {}",
        display_version.unwrap_or("not reported"),
        edition.unwrap_or("not reported"),
    )
}

/// Build, Windows version and capture-border state for the shareable report.
pub fn environment_report() -> String {
    let border = match crate::capture::request_borderless_access() {
        Ok(true) => "allowed; the capture border is hidden".to_owned(),
        Ok(false) if !crate::capture::capture_border_can_be_hidden() => {
            "not available in this Windows; clipzy uses Desktop Duplication, which has no border"
                .to_owned()
        }
        Ok(false) => "denied; the capture border stays visible".to_owned(),
        Err(error) => format!("unknown ({error})"),
    };
    format!(
        "clipzy: {}\n\
         Windows: {}\n\
         MSIX package identity: {}\n\
         Borderless capture: {border}\n\n",
        env!("CARGO_PKG_VERSION"),
        windows_version(),
        if crate::capture::has_package_identity() {
            "yes"
        } else {
            "no"
        },
    )
}

/// Identifies the graphics card behind `device`.
pub fn inspect_d3d11_device(device: &ID3D11Device) -> Result<D3d11AdapterInfo, String> {
    let creation_flags = unsafe { device.GetCreationFlags() };
    let feature_level = unsafe { device.GetFeatureLevel() }.0 as u32;
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|error| format!("Could not cast WGC D3D11 device to IDXGIDevice: {error}"))?;
    let adapter = unsafe { dxgi_device.GetAdapter() }
        .map_err(|error| format!("IDXGIDevice::GetAdapter failed: {error}"))?;
    let description = unsafe { adapter.GetDesc() }
        .map_err(|error| format!("IDXGIAdapter::GetDesc failed: {error}"))?;

    let adapter_name = String::from_utf16_lossy(&description.Description)
        .trim_end_matches('\0')
        .trim()
        .to_owned();

    Ok(D3d11AdapterInfo {
        adapter_name: if adapter_name.is_empty() {
            "Unknown DXGI adapter".to_owned()
        } else {
            adapter_name
        },
        vendor_name: adapter_vendor_name(description.VendorId),
        vendor_id: description.VendorId,
        device_id: description.DeviceId,
        subsystem_id: description.SubSysId,
        revision: description.Revision,
        dedicated_video_memory_mib: (description.DedicatedVideoMemory as u64) / MEBIBYTE,
        dedicated_system_memory_mib: (description.DedicatedSystemMemory as u64) / MEBIBYTE,
        shared_system_memory_mib: (description.SharedSystemMemory as u64) / MEBIBYTE,
        feature_level,
        creation_flags,
    })
}

/// Video memory of clipzy itself and how much Windows currently allows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoMemoryUsage {
    /// Memory clipzy uses on the graphics card.
    pub used_mib: u64,
    /// Share Windows grants clipzy; it shrinks when other programs fill the card.
    pub budget_mib: u64,
    /// Memory clipzy uses in system RAM through the graphics driver.
    pub shared_used_mib: u64,
}

/// Reads clipzy's video memory on the adapter behind `device`. Returns `None`
/// when Windows does not report it; callers only log the values.
pub fn video_memory_usage(device: &ID3D11Device) -> Option<VideoMemoryUsage> {
    let device: IDXGIDevice = device.cast().ok()?;
    let adapter: IDXGIAdapter3 = unsafe { device.GetAdapter() }.ok()?.cast().ok()?;
    let query = |segment| {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: `info` is writable and outlives the call.
        unsafe { adapter.QueryVideoMemoryInfo(0, segment, &mut info) }.ok()?;
        Some(info)
    };
    let local = query(DXGI_MEMORY_SEGMENT_GROUP_LOCAL)?;
    let shared = query(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL).unwrap_or_default();
    Some(VideoMemoryUsage {
        used_mib: local.CurrentUsage / MEBIBYTE,
        budget_mib: local.Budget / MEBIBYTE,
        shared_used_mib: shared.CurrentUsage / MEBIBYTE,
    })
}

/// Identifies the graphics card that capture would use, for the hardware report.
pub fn selected_capture_device_report() -> String {
    match windows_capture::d3d11::create_d3d_device_for_capture() {
        Ok((device, _context, device_type)) => {
            let warp_force_override = std::env::var_os("WINDOWS_CAPTURE_FORCE_WARP")
                .is_some_and(|value| value.to_string_lossy() == "1");
            let mut report = format!(
                "D3D11 capture device path: {}\nWINDOWS_CAPTURE_FORCE_WARP override: {}\n",
                device_type_name(device_type),
                warp_force_override
            );
            match inspect_d3d11_device(&device) {
                Ok(info) => report.push_str(&info.report_lines()),
                Err(error) => report.push_str(&format!(
                    "Adapter identity query failed (non-fatal): {error}\n"
                )),
            }
            if device_type == D3dDeviceType::Warp {
                report.push_str(
                    "WARP note: capture uses software rasterization; clipzy selects its CPU H.264 path.\n",
                );
            }
            report
        }
        Err(error) => format!(
            "D3D11 capture device creation failed: {error}\n\
             This does not prevent the report from listing Media Foundation encoders.\n"
        ),
    }
}

pub const fn adapter_vendor_name(vendor_id: u32) -> &'static str {
    match vendor_id {
        0x10DE => "NVIDIA",
        0x1002 | 0x1022 => "AMD",
        0x8086 => "Intel",
        0x1414 => "Microsoft / software adapter",
        _ => "Unknown / other vendor",
    }
}

pub const fn device_type_name(device_type: D3dDeviceType) -> &'static str {
    match device_type {
        D3dDeviceType::Hardware => "hardware D3D11 adapter",
        D3dDeviceType::Warp => "WARP software rasterizer",
    }
}

pub const fn feature_level_name(feature_level: u32) -> &'static str {
    match feature_level {
        0xC200 => "12_2",
        0xC100 => "12_1",
        0xC000 => "12_0",
        0xB100 => "11_1",
        0xB000 => "11_0",
        0xA100 => "10_1",
        0xA000 => "10_0",
        0x9300 => "9_3",
        0x9200 => "9_2",
        0x9100 => "9_1",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::{adapter_vendor_name, feature_level_name, format_windows_version};

    #[test]
    fn windows_family_comes_from_the_build_number() {
        assert_eq!(
            format_windows_version(
                Some("26200"),
                Some(7171),
                Some("25H2"),
                Some("Professional")
            ),
            "Windows 11, build 26200.7171, version 25H2, edition Professional"
        );
        assert_eq!(
            format_windows_version(Some("19045"), None, Some("22H2"), None),
            "Windows 10 or older, build 19045, version 22H2, edition not reported"
        );
        assert_eq!(
            format_windows_version(None, Some(1), None, None),
            "unknown Windows version"
        );
    }

    /// `cargo test -p clipzy video_memory_grows -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a graphics card"]
    fn video_memory_grows_with_new_textures_and_is_cheap_to_read() {
        use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};

        let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
        let before = super::video_memory_usage(&device).unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 4_096,
            Height: 4_096,
            MipLevels: 1,
            ArraySize: 4,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let (mut texture, mut target) = (None, None);
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .unwrap();
            device
                .CreateRenderTargetView(texture.as_ref().unwrap(), None, Some(&mut target))
                .unwrap();
            // The driver reserves the memory only when the texture is used.
            context.ClearRenderTargetView(target.as_ref().unwrap(), &[0.5; 4]);
            context.Flush();
        }
        let mut after = before;
        for _ in 0..100 {
            after = super::video_memory_usage(&device).unwrap();
            if after.used_mib >= before.used_mib + 200 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let started = std::time::Instant::now();
        for _ in 0..100 {
            super::video_memory_usage(&device).unwrap();
        }
        println!(
            "{before:?} -> {after:?}, {:?} per read",
            started.elapsed() / 100
        );
        assert!(after.used_mib >= before.used_mib + 200);
        assert!(after.budget_mib > 0);
    }
    #[test]
    fn classifies_common_gpu_vendors_from_pci_ids() {
        assert_eq!(adapter_vendor_name(0x10DE), "NVIDIA");
        assert_eq!(adapter_vendor_name(0x1002), "AMD");
        assert_eq!(adapter_vendor_name(0x1022), "AMD");
        assert_eq!(adapter_vendor_name(0x8086), "Intel");
        assert_eq!(adapter_vendor_name(0x1414), "Microsoft / software adapter");
        assert_eq!(adapter_vendor_name(0x1234), "Unknown / other vendor");
    }

    #[test]
    fn formats_common_d3d_feature_levels() {
        assert_eq!(feature_level_name(0xC200), "12_2");
        assert_eq!(feature_level_name(0xB100), "11_1");
        assert_eq!(feature_level_name(0xB000), "11_0");
        assert_eq!(feature_level_name(0xA100), "10_1");
        assert_eq!(feature_level_name(0x9100), "9_1");
        assert_eq!(feature_level_name(0xFFFF), "unknown");
    }
}
