//! How to record, taken from the settings.

use clipzy_core::AppConfig;

pub(super) const SEGMENT_DURATION_MS: u64 = 2_000;
/// Extra video kept beyond the clip length, for a hotkey that Windows delivers late.
/// From then on the clip itself keeps what it needs.
pub(super) const REPLAY_HEADROOM_MS: u64 = 2_000;
/// Extra sound. Saving waits up to five seconds for the encoder, and the sound of
/// the start of the clip must not be dropped meanwhile.
pub(super) const AUDIO_HEADROOM_MS: u64 = 7_000;
/// Encoded video kept in RAM; older video goes to disk. A 30-second replay at
/// 1080p60 needs about 180 MiB, so it never touches the disk.
pub(super) const NORMAL_MEMORY_BUDGET: u64 = 256 * 1024 * 1024;
pub(super) const NORMAL_DISK_BUDGET: u64 = 2 * 1024 * 1024 * 1024;

/// Runtime values taken from saved clipzy preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureOptions {
    pub retention_ms: u64,
    pub frame_rate: u32,
    /// Height of the encoded frame chosen by the user (480/720/1080). Monitors
    /// that are not taller than this are captured at their native size.
    pub target_height: u32,
    pub bitrate: u32,
    pub segment_duration_ms: u64,
    pub(super) memory_budget_bytes: u64,
    pub(super) disk_budget_bytes: u64,
}

/// Whether capture must restart to use `next`. Keep it in step with what
/// `CaptureOptions::from_config` reads: a restart loses the recorded replay.
pub fn capture_options_changed(previous: &AppConfig, next: &AppConfig) -> bool {
    CaptureOptions::from_config(previous) != CaptureOptions::from_config(next)
}

/// 40 Mbps at 1080p60, scaled by size and frame rate. The limits keep 480p sharp
/// and very wide screens reasonable.
pub(super) fn automatic_bitrate(width: u32, height: u32, frame_rate: u32) -> u32 {
    const REFERENCE_WIDTH: u64 = 1_920;
    const REFERENCE_HEIGHT: u64 = 1_080;
    const REFERENCE_FPS: u64 = 60;
    const REFERENCE_BITRATE: u64 = 40_000_000;
    const MINIMUM_BITRATE: u64 = 2_500_000;
    const MAXIMUM_BITRATE: u64 = 50_000_000;

    let pixels = u64::from(width) * u64::from(height);
    let fps = u64::from(frame_rate.clamp(30, 60));
    let scaled =
        REFERENCE_BITRATE * pixels * fps / (REFERENCE_WIDTH * REFERENCE_HEIGHT * REFERENCE_FPS);

    scaled.clamp(MINIMUM_BITRATE, MAXIMUM_BITRATE) as u32
}

pub(super) fn automatic_bitrate_for_height(target_height: u32, frame_rate: u32) -> u32 {
    // Config comparison has no monitor dimensions yet, so estimate 16:9.
    let target_width = (u64::from(target_height) * 16).div_ceil(9);
    automatic_bitrate(target_width as u32, target_height, frame_rate)
}

impl CaptureOptions {
    pub(super) fn audio_retention_ms(&self) -> u64 {
        self.retention_ms - REPLAY_HEADROOM_MS + AUDIO_HEADROOM_MS
    }

    pub(super) fn gop_seconds(&self) -> u32 {
        (self.segment_duration_ms / 1_000).max(1) as u32
    }

    pub fn from_config(config: &AppConfig) -> Self {
        let frame_rate = u32::from(config.frame_rate.value());
        let target_height = config.resolution.height();
        let bitrate = automatic_bitrate_for_height(target_height, frame_rate);
        Self {
            retention_ms: u64::from(config.clip_seconds.clamp(5, 600)) * 1_000 + REPLAY_HEADROOM_MS,
            frame_rate,
            target_height,
            bitrate,
            segment_duration_ms: SEGMENT_DURATION_MS,
            memory_budget_bytes: NORMAL_MEMORY_BUDGET,
            disk_budget_bytes: NORMAL_DISK_BUDGET,
        }
    }
}
