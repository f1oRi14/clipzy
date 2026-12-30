//! The screen image, the same for both ways of reading the screen.

use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows_capture::frame::Frame;

use super::cadence::is_same_image;
use crate::{
    gpu_timing::GpuStepTime,
    screen_duplication::{ScreenDuplication, ScreenWaits},
};

/// One image of the screen, whichever Windows API delivered it.
pub(super) trait ScreenFrame {
    /// Capture method, for the log.
    fn method(&self) -> &'static str;
    fn device(&self) -> &ID3D11Device;
    fn device_context(&self) -> &ID3D11DeviceContext;
    fn texture(&self) -> &ID3D11Texture2D;
    fn desc(&self) -> D3D11_TEXTURE2D_DESC;
    /// Performance counter time in 100 ns units, the clock audio uses too.
    fn timestamp_100ns(&self) -> Result<i64, String>;
    /// Whether this is the previous image with only the mouse pointer redrawn.
    /// Asked only when the timestamp repeats.
    fn is_previous_image(&self) -> bool;
    /// Images of this session that Windows replaced before they were read.
    fn missed_updates(&self) -> u64;
    /// Waits of the capture method itself, if it has any.
    fn waits(&self) -> ScreenWaits {
        ScreenWaits::default()
    }
    /// Work of the graphics card to copy each screen image, if clipzy does it.
    fn take_copy_gpu_time(&self) -> GpuStepTime {
        GpuStepTime::default()
    }
}

impl ScreenFrame for Frame<'_> {
    fn method(&self) -> &'static str {
        "Windows Graphics Capture"
    }

    fn device(&self) -> &ID3D11Device {
        self.device()
    }

    fn device_context(&self) -> &ID3D11DeviceContext {
        self.device_context()
    }

    fn texture(&self) -> &ID3D11Texture2D {
        self.as_raw_texture()
    }

    fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        *self.desc()
    }

    fn timestamp_100ns(&self) -> Result<i64, String> {
        self.timestamp()
            .map(|timestamp| timestamp.Duration)
            .map_err(|error| format!("Could not read WGC frame timestamp: {error}"))
    }

    fn is_previous_image(&self) -> bool {
        // Older Windows versions do not report changed regions; there every
        // repeated timestamp counts as a new image.
        self.dirty_regions().is_ok_and(|regions| {
            let areas = regions.iter().map(|region| {
                u64::try_from(region.width).unwrap_or(0) * u64::try_from(region.height).unwrap_or(0)
            });
            is_same_image(areas, self.width(), self.height())
        })
    }

    fn missed_updates(&self) -> u64 {
        0
    }
}

pub(super) struct DuplicatedFrame<'a> {
    pub(super) screen: &'a ScreenDuplication,
    pub(super) timestamp_100ns: i64,
}

impl ScreenFrame for DuplicatedFrame<'_> {
    fn method(&self) -> &'static str {
        "Desktop Duplication"
    }

    fn device(&self) -> &ID3D11Device {
        self.screen.device()
    }

    fn device_context(&self) -> &ID3D11DeviceContext {
        self.screen.context()
    }

    fn texture(&self) -> &ID3D11Texture2D {
        self.screen.texture()
    }

    fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the output outlives the call.
        unsafe { self.screen.texture().GetDesc(&mut desc) };
        desc
    }

    fn timestamp_100ns(&self) -> Result<i64, String> {
        Ok(self.timestamp_100ns)
    }

    fn is_previous_image(&self) -> bool {
        // `ScreenDuplication` already leaves those out.
        false
    }

    fn missed_updates(&self) -> u64 {
        self.screen.missed_updates()
    }

    fn waits(&self) -> ScreenWaits {
        self.screen.waits()
    }

    fn take_copy_gpu_time(&self) -> GpuStepTime {
        self.screen.take_copy_gpu_time()
    }
}
