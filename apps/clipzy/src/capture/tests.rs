use super::options::{REPLAY_FINALIZATION_HEADROOM_MS, automatic_bitrate_for_height};
use super::*;
use clipzy_core::{AppConfig, FrameRate, Resolution};

#[test]
fn gpu_surface_pool_covers_an_idle_burst_and_stays_bounded_at_4k() {
    assert_eq!(gpu_surface_pool_capacity(1920, 1080), 12);
    assert_eq!(gpu_surface_pool_capacity(2560, 1440), 8);
    assert!(gpu_surface_pool_capacity(2560, 1440) >= cadence::IDLE_REPEAT_MAX_BURST);
    assert_eq!(gpu_surface_pool_capacity(3840, 2160), 4);
}

#[test]
fn gpu_surface_route_is_preferred_by_default_and_can_be_overridden() {
    assert!(gpu_surface_capture_preferred_from_env(None));
    for value in ["1", "true", "TRUE", "yes", "on", " On ", "auto", "prefer"] {
        assert!(
            gpu_surface_capture_preferred_from_env(Some(value)),
            "expected {value:?} to prefer the GPU-surface route"
        );
    }
    for value in ["", "0", "false", "no", "off", "enabled", "  "] {
        assert!(
            !gpu_surface_capture_preferred_from_env(Some(value)),
            "expected {value:?} to force the system-memory/readback route"
        );
    }
}

#[test]
fn hotkey_and_save_destination_changes_do_not_restart_capture() {
    let previous = AppConfig::default();
    let mut next = previous.clone();
    next.hotkey = "F9".to_owned();
    next.save_directory = std::path::PathBuf::from("C:\\clips");
    next.system_audio_volume_percent = 75;
    next.microphone_volume_percent = 80;

    assert!(!capture_options_changed(&previous, &next));
}

#[test]
fn capture_retention_includes_final_gop_headroom() {
    let config = AppConfig::default();
    let options = CaptureOptions::from_config(&config);
    assert_eq!(
        options.retention_ms,
        u64::from(config.clip_seconds) * 1_000 + REPLAY_FINALIZATION_HEADROOM_MS
    );
}

#[test]
fn replay_duration_changes_restart_capture_retention() {
    let previous = AppConfig::default();
    let mut next = previous.clone();
    next.clip_seconds = previous.clip_seconds - 5;

    assert!(capture_options_changed(&previous, &next));
}

#[test]
fn frame_rate_and_resolution_changes_restart_capture() {
    let previous = AppConfig::default();
    let mut next = previous.clone();
    next.frame_rate = FrameRate::Fps30;
    assert!(capture_options_changed(&previous, &next));

    let mut next = previous.clone();
    next.resolution = Resolution::P720;
    assert!(capture_options_changed(&previous, &next));
}

#[test]
fn default_replay_fits_in_memory_without_spilling_to_disk() {
    let options = CaptureOptions::from_config(&AppConfig {
        clip_seconds: 30,
        resolution: clipzy_core::Resolution::P1080,
        frame_rate: clipzy_core::FrameRate::Fps60,
        ..AppConfig::default()
    });
    let expected_bytes = u64::from(options.bitrate) / 8 * options.retention_ms / 1_000;
    // Leave room for encoder overshoot and the GOP being evicted.
    assert!(expected_bytes * 5 / 4 < options.memory_budget_bytes);
}

#[test]
fn automatic_bitrate_scales_with_resolution_and_frame_rate() {
    assert_eq!(automatic_bitrate(1_920, 1_080, 60), 40_000_000);
    assert_eq!(automatic_bitrate(1_280, 720, 60), 17_777_777);
    assert_eq!(automatic_bitrate(854, 480, 60), 7_907_407);
    assert_eq!(automatic_bitrate(1_920, 1_080, 30), 20_000_000);
    assert_eq!(automatic_bitrate(854, 480, 30), 3_953_703);
    assert_eq!(automatic_bitrate(2_560, 1_080, 60), 50_000_000);
    assert_eq!(automatic_bitrate(3_840, 2_160, 60), 50_000_000);
    assert_eq!(automatic_bitrate_for_height(1_080, 60), 40_000_000);
}

#[test]
fn resolution_changes_restart_capture() {
    let previous = AppConfig::default();
    let mut next = previous.clone();
    next.resolution = Resolution::P720;

    assert!(capture_options_changed(&previous, &next));
}

#[test]
fn capture_options_follow_the_selected_resolution_height() {
    let mut config = AppConfig::default();
    for (resolution, height) in [
        (Resolution::P480, 480),
        (Resolution::P720, 720),
        (Resolution::P1080, 1080),
    ] {
        config.resolution = resolution;
        assert_eq!(CaptureOptions::from_config(&config).target_height, height);
    }
}
