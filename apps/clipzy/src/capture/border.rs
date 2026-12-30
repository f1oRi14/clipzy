//! The yellow border that Windows draws around a captured screen.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use windows::{
    ApplicationModel::Package,
    Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind},
    Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
};
use windows_capture::graphics_capture_api::GraphicsCaptureApi;

/// Longest wait for Windows' borderless-capture answer in an unpackaged build.
pub(super) const BORDERLESS_ACCESS_TIMEOUT: Duration = Duration::from_secs(3);
/// How often to re-check the permission after the user opens the setting.
pub(super) const BORDERLESS_ACCESS_POLL_INTERVAL: Duration = Duration::from_secs(1);

static YELLOW_BORDER_FIX: AtomicBool = AtomicBool::new(false);

/// Some Windows versions draw the border again when a game fills the screen, even
/// though they allowed clipzy to hide it. Desktop Duplication never has one.
/// Applies to the next capture session.
pub fn set_yellow_border_fix(enabled: bool) {
    YELLOW_BORDER_FIX.store(enabled, Ordering::Relaxed);
}

pub(super) fn yellow_border_fix() -> bool {
    YELLOW_BORDER_FIX.load(Ordering::Relaxed)
}

/// Whether this process runs with an MSIX package identity (full or sparse).
pub fn has_package_identity() -> bool {
    Package::Current().is_ok()
}

/// Whether this Windows build lets an application hide the capture border. The
/// answer cannot change, so Windows is asked only once: every capture session
/// needs it, on a thread that does not keep the Windows Runtime loaded.
pub fn capture_border_can_be_hidden() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false))
}

pub(super) fn query_borderless_access() -> Result<AppCapabilityAccessStatus, String> {
    GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        .map_err(|error| format!("Could not request Windows borderless-capture access: {error}"))?
        .join()
        .map_err(|error| format!("Windows borderless-capture consent request failed: {error}"))
}

/// Waits until Windows allows borderless capture, up to `timeout`. Blocks, so
/// call it from a background thread.
pub fn wait_for_borderless_access(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match query_borderless_access() {
            Ok(AppCapabilityAccessStatus::Allowed) => return true,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "Could not check borderless capture access");
                return false;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(BORDERLESS_ACCESS_POLL_INTERVAL);
    }
}

/// Asks Windows for permission to capture without the colored border.
///
/// The request is made for packaged and unpackaged builds alike. Windows can
/// prompt a packaged app that declares `graphicsCaptureWithoutBorder`; for a
/// plain desktop executable the answer comes from Settings > Privacy & security
/// > Screenshot borders. A denial is respected: capture continues and the
/// > system border stays visible.
pub fn request_borderless_access() -> Result<bool, String> {
    if !capture_border_can_be_hidden() {
        tracing::info!(
            "This Windows build cannot hide the Windows Graphics Capture border; Desktop Duplication is used instead"
        );
        return Ok(false);
    }

    let packaged = has_package_identity();
    let access = if packaged {
        // Windows may show its consent prompt here, so wait for the user.
        query_borderless_access()?
    } else {
        // No prompt is expected without package identity. Bound the wait so an
        // unresponsive Windows service can never keep the app from opening.
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipzy-borderless-access".to_owned())
            .spawn(move || {
                let _ = sender.send(query_borderless_access());
            })
            .map_err(|error| format!("Could not start the borderless-access request: {error}"))?;
        receiver
            .recv_timeout(BORDERLESS_ACCESS_TIMEOUT)
            .map_err(|error| {
                format!("Windows did not answer the borderless-capture request: {error}")
            })??
    };

    let granted = access == AppCapabilityAccessStatus::Allowed;
    if granted {
        tracing::info!(packaged, "Windows granted borderless screen-capture access");
    } else {
        tracing::warn!(
            packaged,
            status = ?access,
            "Windows did not grant borderless screen-capture access; the system border will remain visible until it is allowed in Settings > Privacy & security > Screenshot borders"
        );
    }
    Ok(granted)
}
