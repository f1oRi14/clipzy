//! GPU-side BGRA downscaling for the capture pipeline.
//!
//! The Windows Graphics Capture surface is scaled by the GPU's fixed-function
//! D3D11 video processor into a smaller BGRA8 texture *before* the staging
//! copy. Only the smaller frame crosses to system memory, so 720p and 480p
//! captures move 2.25x and 5x fewer bytes than a 1080p readback, and the
//! encoder simply receives smaller frames. When the requested size is not
//! smaller than the monitor, no scaler is created and the original pipeline
//! is used unchanged.

use parking_lot::Mutex;
use std::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, Ordering},
};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::{BOOL, Interface};

use crate::{
    gpu_timing::{GpuStepTime, GpuStepTimer},
    nv12_shader::{Nv12Planes, Nv12Shader},
};
// Bits of D3D11_VIDEO_PROCESSOR_COLOR_SPACE: YCbCr_Matrix is bit 2, and
// Nominal_Range occupies bits 4-5 with 1 meaning 16-235.
const COLOR_SPACE_BT709_MATRIX: u32 = 1 << 2;
const COLOR_SPACE_STUDIO_RANGE: u32 = 1 << 4;

/// Size of the video for a monitor, keeping its proportions. Both sides are even,
/// as H.264 needs. `None` if the monitor is not larger than the target.
pub fn scaled_output_dimensions(
    native_width: u32,
    native_height: u32,
    target_height: u32,
) -> Option<(u32, u32)> {
    let target_height = target_height & !1;
    if native_width == 0 || native_height == 0 || target_height == 0 {
        return None;
    }
    if target_height >= native_height {
        return None;
    }
    let exact_width = f64::from(native_width) * f64::from(target_height) / f64::from(native_height);
    let width = ((exact_width / 2.0).round() as u32)
        .saturating_mul(2)
        .max(2);
    Some((width, target_height))
}

/// One reusable D3D11 video processor that scales a BGRA8 texture into a
/// fixed-size BGRA8 render-target texture on the capture device.
pub struct GpuScaler {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    output_desc: D3D11_TEXTURE2D_DESC,
    input_width: u32,
    input_height: u32,
}

impl GpuScaler {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
    ) -> Result<Self, String> {
        let video_device: ID3D11VideoDevice = device.cast().map_err(|error| {
            format!("The capture D3D11 device does not expose a video device: {error}")
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|error| {
            format!("The capture D3D11 context does not expose a video context: {error}")
        })?;

        let frame_rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: frame_rate,
            InputWidth: input_width,
            InputHeight: input_height,
            OutputFrameRate: frame_rate,
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `content` is a fully initialized descriptor.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
            .map_err(|error| format!("Could not create the video processor enumerator: {error}"))?;

        // SAFETY: plain capability query on the enumerator created above.
        let support = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
            .map_err(|error| {
            format!("Could not query video processor BGRA support: {error}")
        })?;
        let required = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0
            | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
        if support & required != required {
            return Err(format!(
                "The video processor cannot use BGRA8 as both input and output (support flags {support:#x})"
            ));
        }

        // SAFETY: rate conversion index 0 always exists.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|error| format!("Could not create the video processor: {error}"))?;

        let output_desc = D3D11_TEXTURE2D_DESC {
            Width: output_width,
            Height: output_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output_texture = None;
        // SAFETY: `output_desc` is valid and `output_texture` receives the result.
        unsafe { device.CreateTexture2D(&output_desc, None, Some(&mut output_texture)) }
            .map_err(|error| format!("Could not allocate the scaled output texture: {error}"))?;
        let output_texture =
            output_texture.ok_or_else(|| "D3D11 returned no scaled output texture".to_owned())?;

        let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        // SAFETY: the texture, enumerator and descriptor are valid and compatible.
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &output_texture,
                &enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|error| format!("Could not create the video processor output view: {error}"))?;
        let output_view = output_view
            .ok_or_else(|| "D3D11 returned no video processor output view".to_owned())?;

        // Identical (default) color spaces on both sides make this a pure
        // resample: no RGB range or matrix conversion is applied to the pixels.
        let color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        let rectangle = RECT {
            left: 0,
            top: 0,
            right: output_width as i32,
            bottom: output_height as i32,
        };
        // SAFETY: configures the processor created above; every pointer outlives the calls.
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &color_space);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &color_space);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&rectangle as *const RECT),
            );
            video_context.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&rectangle as *const RECT),
            );
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            output_texture,
            output_view,
            output_desc,
            input_width,
            input_height,
        })
    }

    /// Scaled BGRA8 texture. It is rewritten by every `scale` call.
    pub fn output_texture(&self) -> &ID3D11Texture2D {
        &self.output_texture
    }

    pub fn output_desc(&self) -> D3D11_TEXTURE2D_DESC {
        self.output_desc
    }

    /// Whether this scaler was built for source frames of this size.
    pub fn accepts_input(&self, width: u32, height: u32) -> bool {
        self.input_width == width && self.input_height == height
    }

    /// Scales `source` into the output texture, without waiting for the graphics card.
    pub fn scale(&self, source: &ID3D11Texture2D) -> Result<(), String> {
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        // SAFETY: `source` is the current WGC frame texture on the same device.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|error| format!("Could not create the video processor input view: {error}"))?;
        let input_view =
            input_view.ok_or_else(|| "D3D11 returned no video processor input view".to_owned())?;

        let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL::from(true),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        }];
        // SAFETY: the stream array and the views it references outlive the call.
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
        };
        // The stream holds the input view in a ManuallyDrop; release it here.
        for stream in streams {
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
        }
        result.map_err(|error| format!("GPU scaling (VideoProcessorBlt) failed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{GpuNv12PoolLedger, GpuSurfaceSlotState, scaled_output_dimensions};

    impl GpuNv12PoolLedger {
        fn all_slots_free(&self) -> bool {
            self.states
                .iter()
                .all(|state| *state == GpuSurfaceSlotState::Free)
        }

        fn slot_is_quarantined(&self, slot: usize) -> bool {
            self.states
                .get(slot)
                .is_some_and(|state| *state == GpuSurfaceSlotState::Quarantined)
        }
    }

    #[test]
    fn full_hd_monitor_scales_to_the_selected_height_keeping_aspect_ratio() {
        assert_eq!(scaled_output_dimensions(1920, 1080, 720), Some((1280, 720)));
        assert_eq!(scaled_output_dimensions(1920, 1080, 480), Some((854, 480)));
    }

    #[test]
    fn larger_monitors_are_capped_to_the_selected_height() {
        assert_eq!(
            scaled_output_dimensions(2560, 1440, 1080),
            Some((1920, 1080))
        );
        assert_eq!(scaled_output_dimensions(2560, 1440, 720), Some((1280, 720)));
        assert_eq!(
            scaled_output_dimensions(3840, 2160, 1080),
            Some((1920, 1080))
        );
    }

    #[test]
    fn unusual_aspect_ratios_produce_even_dimensions() {
        assert_eq!(scaled_output_dimensions(1920, 1200, 720), Some((1152, 720)));
        assert_eq!(scaled_output_dimensions(1366, 768, 720), Some((1280, 720)));
        assert_eq!(scaled_output_dimensions(2560, 1080, 480), Some((1138, 480)));
        for (width, height, target) in [(1366, 768, 480), (3440, 1440, 720), (1600, 900, 480)] {
            let (scaled_width, scaled_height) =
                scaled_output_dimensions(width, height, target).unwrap();
            assert_eq!(scaled_width % 2, 0);
            assert_eq!(scaled_height % 2, 0);
        }
    }

    #[test]
    fn no_scaling_when_the_target_is_not_smaller_than_the_monitor() {
        assert_eq!(scaled_output_dimensions(1920, 1080, 1080), None);
        assert_eq!(scaled_output_dimensions(1280, 720, 1080), None);
        assert_eq!(scaled_output_dimensions(1920, 1080, u32::MAX), None);
        assert_eq!(scaled_output_dimensions(0, 1080, 720), None);
        assert_eq!(scaled_output_dimensions(1920, 1080, 0), None);
    }

    #[test]
    fn bounded_pool_never_acquires_more_than_its_capacity() {
        let mut pool = GpuNv12PoolLedger::new(3).unwrap();
        let first = pool.try_acquire().unwrap();
        let second = pool.try_acquire().unwrap();
        let third = pool.try_acquire().unwrap();
        assert_eq!(pool.try_acquire(), None);
        assert_ne!(first, second);
        assert_ne!(first, third);
        assert_ne!(second, third);
        assert_eq!(pool.snapshot().high_watermark, 3);
    }

    #[test]
    fn pool_acquisition_rotates_fairly_across_released_slots() {
        let mut pool = GpuNv12PoolLedger::new(3).unwrap();
        let first = pool.try_acquire().unwrap();
        let second = pool.try_acquire().unwrap();
        let third = pool.try_acquire().unwrap();
        assert_eq!([first, second, third], [0, 1, 2]);

        for (slot, pts) in [(first, 10), (second, 20), (third, 30)] {
            pool.mark_ready(slot, pts).unwrap();
            pool.mark_submitted(slot, pts).unwrap();
            pool.release_matched_output(slot, pts).unwrap();
        }

        assert_eq!(pool.try_acquire(), Some(0));
        pool.quarantine(0).unwrap();
        assert_eq!(pool.try_acquire(), Some(1));
        pool.quarantine(1).unwrap();
        assert_eq!(pool.try_acquire(), Some(2));
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.acquisition_counts, vec![2, 2, 2]);
        assert_eq!(snapshot.reuse_counts, vec![1, 1, 1]);
    }

    #[test]
    fn only_matching_process_output_releases_a_submitted_slot() {
        let mut pool = GpuNv12PoolLedger::new(1).unwrap();
        let slot = pool.try_acquire().unwrap();
        pool.mark_ready(slot, 1234).unwrap();
        pool.mark_submitted(slot, 1234).unwrap();
        assert!(pool.release_matched_output(slot, 1235).is_err());
        assert_eq!(pool.try_acquire(), None);
        pool.release_matched_output(slot, 1234).unwrap();
        // The matching ProcessOutput is the release point: the slot must be
        // free before a subsequent acquisition is allowed to reuse it.
        assert!(pool.all_slots_free());

        assert_eq!(pool.try_acquire(), Some(slot));
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.acquisition_counts, vec![2]);
        assert_eq!(snapshot.reuse_counts, vec![1]);
        assert_eq!(snapshot.released_count, 1);
        assert!(!pool.all_slots_free());

        // Complete a second ownership cycle so the test also verifies that a
        // reused slot can be submitted and released again without stale state.
        pool.mark_ready(slot, 5678).unwrap();
        pool.mark_submitted(slot, 5678).unwrap();
        pool.release_matched_output(slot, 5678).unwrap();
        assert!(pool.all_slots_free());
        assert_eq!(pool.snapshot().released_count, 2);
    }

    #[test]
    fn cancel_ready_queue_rejection_returns_slot_without_counting_mft_release() {
        let mut pool = GpuNv12PoolLedger::new(1).unwrap();
        let slot = pool.try_acquire().unwrap();
        pool.mark_ready(slot, 9_000).unwrap();
        pool.cancel_ready_submission(slot, 9_000).unwrap();

        let snapshot = pool.snapshot();
        assert_eq!(snapshot.free_slots, 1);
        assert_eq!(snapshot.busy_slots, 0);
        assert_eq!(snapshot.released_count, 0);
    }

    /// Queues a frame the way capture does; returns whether it was kept and the
    /// slot it uses.
    fn offer(pool: &mut GpuNv12PoolLedger, timestamp: i64) -> Option<usize> {
        let slot = pool.try_acquire().or_else(|| {
            pool.try_replace_waiting(timestamp)
                .map(|replacement| replacement.slot)
        })?;
        pool.mark_ready(slot, timestamp).unwrap();
        Some(slot)
    }

    #[test]
    fn a_full_pool_replaces_the_waiting_frame_with_the_closest_neighbours() {
        let mut pool = GpuNv12PoolLedger::new(4).unwrap();
        let first = offer(&mut pool, 0).unwrap();
        assert!(pool.claim_for_encoder(first, 0).unwrap());
        offer(&mut pool, 200).unwrap();
        let closest = offer(&mut pool, 250).unwrap();
        offer(&mut pool, 400).unwrap();

        // 250 sits between 200 and 400; removing it leaves 200, less than the
        // 250 left by 200 (0..250) or by 400 (250..600).
        let replacement = pool.try_replace_waiting(600).unwrap();
        assert_eq!(replacement.slot, closest);
        assert_eq!(replacement.remaining_gap_100ns, 200);
        assert_eq!(pool.snapshot().busy_slots, 4);
        pool.mark_ready(closest, 600).unwrap();

        // The worker skips the old frame once and encodes the new one, which
        // uses the same slot.
        assert!(!pool.claim_for_encoder(closest, 250).unwrap());
        assert!(pool.claim_for_encoder(closest, 250).is_err());
        assert!(pool.claim_for_encoder(closest, 600).unwrap());
        pool.release_matched_output(closest, 600).unwrap();
        assert_eq!(pool.snapshot().free_slots, 1);
    }

    #[test]
    fn frames_in_the_encoder_and_the_first_frame_are_never_replaced() {
        let mut pool = GpuNv12PoolLedger::new(2).unwrap();
        // Nothing was encoded yet: the first frame anchors the timeline.
        offer(&mut pool, 0).unwrap();
        let second = offer(&mut pool, 100).unwrap();
        assert_eq!(pool.try_replace_waiting(1_000).unwrap().slot, second);

        let mut pool = GpuNv12PoolLedger::new(2).unwrap();
        for timestamp in [0, 100] {
            let slot = offer(&mut pool, timestamp).unwrap();
            assert!(pool.claim_for_encoder(slot, timestamp).unwrap());
        }
        assert_eq!(pool.try_replace_waiting(1_000), None);
        assert_eq!(pool.snapshot().busy_slots, 2);
    }

    /// Feeds an even source while the encoder stops for `stall_ms`, and returns
    /// the timestamps that reach it.
    fn frames_kept_during_a_stall(replace: bool, frame_ms: i64, stall_ms: i64) -> Vec<i64> {
        let mut pool = GpuNv12PoolLedger::new(12).unwrap();
        let mut commands = std::collections::VecDeque::new();
        let mut encoding = None;
        let mut kept = Vec::new();
        for now in 0..6_000 {
            if encoding.is_some_and(|(_, _, finish)| now >= finish) {
                let (slot, timestamp, _) = encoding.take().unwrap();
                pool.release_matched_output(slot, timestamp).unwrap();
                kept.push(timestamp);
            }
            if now % frame_ms == 0 && now < 4_000 {
                let slot = if replace {
                    offer(&mut pool, now)
                } else {
                    let slot = pool.try_acquire();
                    if let Some(slot) = slot {
                        pool.mark_ready(slot, now).unwrap();
                    }
                    slot
                };
                if let Some(slot) = slot {
                    commands.push_back((slot, now));
                }
            }
            while encoding.is_none() {
                let Some((slot, timestamp)) = commands.pop_front() else {
                    break;
                };
                if pool.claim_for_encoder(slot, timestamp).unwrap() {
                    let work = if now == 1_000 { stall_ms } else { 7 };
                    encoding = Some((slot, timestamp, now + work));
                }
            }
        }
        assert!(pool.all_slots_free());
        assert!(pool.replaced.is_empty());
        assert!(kept.windows(2).all(|pair| pair[0] < pair[1]));
        kept
    }

    #[test]
    fn an_encoder_stall_leaves_small_gaps_instead_of_one_long_pause() {
        let longest = |frames: &[i64]| {
            frames
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .max()
                .unwrap()
        };
        // Short stalls fit in the pool: nothing is lost.
        assert_eq!(frames_kept_during_a_stall(true, 20, 200).len(), 200);

        for (stall_ms, longest_allowed) in [(300, 40), (430, 60), (700, 100)] {
            let before = frames_kept_during_a_stall(false, 20, stall_ms);
            let after = frames_kept_during_a_stall(true, 20, stall_ms);
            // The encoder does the same work, so it keeps as many frames.
            assert_eq!(after.len(), before.len());
            assert!(
                longest(&after) <= longest_allowed && longest(&after) < longest(&before),
                "{stall_ms} ms: {} -> {}",
                longest(&before),
                longest(&after)
            );
        }
    }

    #[test]
    fn invalid_state_transitions_are_rejected_and_slots_can_be_quarantined() {
        let mut pool = GpuNv12PoolLedger::new(2).unwrap();
        assert!(pool.mark_submitted(0, 42).is_err());
        let slot = pool.try_acquire().unwrap();
        assert!(pool.release_matched_output(slot, 42).is_err());
        pool.quarantine(slot).unwrap();
        assert_eq!(pool.snapshot().quarantined_slots, 1);
        assert_eq!(pool.try_acquire(), Some(1));
        assert!(!pool.all_slots_free());
    }

    #[test]
    fn saturated_pool_recovers_only_after_the_matching_output_releases_a_slot() {
        let mut pool = GpuNv12PoolLedger::new(3).unwrap();
        let slots = [
            pool.try_acquire().unwrap(),
            pool.try_acquire().unwrap(),
            pool.try_acquire().unwrap(),
        ];
        for (slot, pts) in slots.into_iter().zip([100, 200, 300]) {
            pool.mark_ready(slot, pts).unwrap();
            pool.mark_submitted(slot, pts).unwrap();
        }

        assert_eq!(pool.try_acquire(), None);
        assert!(pool.release_matched_output(slots[1], 201).is_err());
        assert_eq!(pool.try_acquire(), None);

        pool.release_matched_output(slots[1], 200).unwrap();
        assert_eq!(pool.try_acquire(), Some(slots[1]));
        assert_eq!(pool.snapshot().high_watermark, 3);
    }

    #[test]
    fn a_sample_the_encoder_still_holds_keeps_its_slot() {
        let mut pool = GpuNv12PoolLedger::new(2).unwrap();
        for timestamp in [10, 20] {
            let slot = pool.try_acquire().unwrap();
            pool.mark_ready(slot, timestamp).unwrap();
            // The sample cannot be released before its output.
            assert!(pool.hold_matched_output(slot, timestamp).is_err());
            pool.mark_submitted(slot, timestamp).unwrap();
        }
        assert!(!pool.held_samples_starve_capture());
        pool.release_held_sample(0, 10);
        assert_eq!(pool.try_acquire(), None);

        pool.hold_matched_output(0, 10).unwrap();
        assert!(pool.held_samples_starve_capture());
        assert_eq!(pool.try_acquire(), None);
        assert_eq!(pool.try_replace_waiting(1_000), None);
        // A late notice about an older use of the slot changes nothing.
        pool.release_held_sample(0, 9);
        assert_eq!(pool.try_acquire(), None);
        pool.release_held_sample(0, 10);
        assert_eq!(pool.try_acquire(), Some(0));

        pool.hold_matched_output(1, 20).unwrap();
        pool.quarantine_busy_slots();
        pool.release_held_sample(1, 20);
        assert!(pool.slot_is_quarantined(1));
    }

    #[test]
    fn failure_quarantines_every_busy_slot_and_prevents_reuse() {
        let mut pool = GpuNv12PoolLedger::new(3).unwrap();
        let submitted = pool.try_acquire().unwrap();
        pool.mark_ready(submitted, 1_000).unwrap();
        pool.mark_submitted(submitted, 1_000).unwrap();
        let ready = pool.try_acquire().unwrap();
        pool.mark_ready(ready, 2_000).unwrap();
        let converting = pool.try_acquire().unwrap();

        assert_eq!(pool.quarantine_busy_slots(), 3);
        assert_eq!(pool.quarantine_busy_slots(), 0);
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.free_slots, 0);
        assert_eq!(snapshot.busy_slots, 0);
        assert_eq!(snapshot.quarantined_slots, 3);
        assert!(pool.slot_is_quarantined(submitted));
        assert_eq!(pool.try_acquire(), None);
        assert!(pool.release_matched_output(submitted, 1_000).is_err());
        assert!(pool.mark_ready(converting, 3_000).is_err());
    }

    #[test]
    fn quarantine_after_partial_drain_preserves_already_released_slots() {
        let mut pool = GpuNv12PoolLedger::new(3).unwrap();
        let first = pool.try_acquire().unwrap();
        pool.mark_ready(first, 10).unwrap();
        pool.mark_submitted(first, 10).unwrap();
        let second = pool.try_acquire().unwrap();
        pool.mark_ready(second, 20).unwrap();
        pool.mark_submitted(second, 20).unwrap();
        let third = pool.try_acquire().unwrap();

        pool.release_matched_output(first, 10).unwrap();
        assert_eq!(pool.quarantine_busy_slots(), 2);
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.free_slots, 1);
        assert_eq!(snapshot.quarantined_slots, 2);
        assert_eq!(snapshot.busy_slots, 0);
        assert_eq!(pool.try_acquire(), Some(first));
        pool.quarantine(first).unwrap();
        assert_eq!(pool.try_acquire(), None);
        assert!(pool.mark_ready(third, 30).is_err());
    }

    /// Reference BT.709 conversion with studio range, as (Y, Cb, Cr).
    fn bt709(red: u8, green: u8, blue: u8) -> [f64; 3] {
        let [r, g, b] = [red, green, blue].map(|value| f64::from(value) / 255.0);
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        [
            16.0 + 219.0 * luma,
            128.0 + 224.0 * (b - luma) / 1.8556,
            128.0 + 224.0 * (r - luma) / 1.5748,
        ]
    }

    /// Run on a PC with a GPU:
    /// `cargo test -p clipzy gpu_conversion_uses -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a D3D11 video processor"]
    fn gpu_conversion_uses_bt709_studio_range() {
        use super::*;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Direct3D11::*;

        const SIZE: u32 = 128;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .unwrap();
        let (device, context) = (device.unwrap(), context.unwrap());
        let converter = GpuNv12Converter::new(&device, &context, SIZE, SIZE, 60).unwrap();

        let mut worst = 0.0_f64;
        for color in [
            [255, 255, 255],
            [0, 0, 0],
            [128, 128, 128],
            [220, 40, 40],
            [40, 180, 60],
            [40, 60, 220],
            [224, 172, 140],
        ] {
            let [red, green, blue] = color;
            let pixels = [blue, green, red, 255].repeat((SIZE * SIZE) as usize);
            let mut desc = converter.output_desc();
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: SIZE * 4,
                SysMemSlicePitch: 0,
            };
            let mut source = None;
            unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
            converter.convert(&source.unwrap()).unwrap();

            let mut desc = converter.output_desc();
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }.unwrap();
            let staging = staging.unwrap();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let actual = unsafe {
                context.CopyResource(&staging, converter.output_texture());
                context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                let (bytes, pitch) = (mapped.pData.cast::<u8>(), mapped.RowPitch as usize);
                let half = SIZE as usize / 2;
                let chroma = pitch * (SIZE as usize + half / 2) + half;
                let actual = [
                    *bytes.add(pitch * half + half),
                    *bytes.add(chroma),
                    *bytes.add(chroma + 1),
                ];
                context.Unmap(&staging, 0);
                actual
            };
            let expected = bt709(red, green, blue);
            println!("RGB {color:?}: NV12 {actual:?}, BT.709 {expected:.0?}");
            for (actual, expected) in actual.iter().zip(expected) {
                worst = worst.max((f64::from(*actual) - expected).abs());
            }
        }
        assert!(worst <= 2.0, "largest difference was {worst:.1}");
    }

    /// One GPU pass that scales and converts must look like scaling first and
    /// converting afterwards, also after the source changes its size:
    /// `cargo test -p clipzy one_pass -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a D3D11 video processor"]
    fn one_pass_scaling_matches_scaling_before_converting() {
        use super::*;
        use windows::Win32::Graphics::Direct3D11::*;

        const OUTPUT: (u32, u32) = (1_280, 720);
        let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
        let separate = GpuNv12Converter::new(&device, &context, OUTPUT.0, OUTPUT.1, 60).unwrap();
        let mut one_pass =
            GpuNv12Converter::new(&device, &context, OUTPUT.0, OUTPUT.1, 60).unwrap();
        let bind = D3D11_BIND_VIDEO_ENCODER.0 as u32;
        let mut surfaces = [
            one_pass.create_surface(bind).unwrap(),
            one_pass.create_surface(bind).unwrap(),
        ];
        let read = |texture: &ID3D11Texture2D| {
            let mut desc = separate.output_desc();
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .unwrap();
                let staging = staging.unwrap();
                context.CopyResource(&staging, texture);
                context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                let (width, rows) = (OUTPUT.0 as usize, OUTPUT.1 as usize * 3 / 2);
                let mut pixels = Vec::with_capacity(width * rows);
                for row in 0..rows {
                    let start = mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize);
                    pixels.extend_from_slice(std::slice::from_raw_parts(start, width));
                }
                context.Unmap(&staging, 0);
                pixels
            }
        };
        for input in [(1_128_u32, 634_u32), (1_920, 1_080), (2_560, 1_440), OUTPUT] {
            let pixels: Vec<u8> = (0..input.1)
                .flat_map(|y| (0..input.0).map(move |x| (x, y)))
                .flat_map(|(x, y)| {
                    let (u, v) = (x * 255 / input.0, y * 255 / input.1);
                    let block = if (u / 16 + v / 16) % 2 == 0 { 200 } else { 40 };
                    [u as u8, v as u8, block, 255]
                })
                .collect();
            let mut desc = separate.output_desc();
            (desc.Width, desc.Height) = input;
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: input.0 * 4,
                SysMemSlicePitch: 0,
            };
            let mut source = None;
            unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
            let source = source.unwrap();

            let scaler =
                GpuScaler::new(&device, &context, input.0, input.1, OUTPUT.0, OUTPUT.1).unwrap();
            scaler.scale(&source).unwrap();
            separate.convert(scaler.output_texture()).unwrap();
            let expected = read(separate.output_texture());

            if !one_pass.accepts_input(input.0, input.1) {
                one_pass = one_pass.resized_input(input, &mut surfaces).unwrap();
            }
            one_pass.convert_into(&source, &surfaces[0]).unwrap();
            one_pass.copy_surface(&surfaces[0], &surfaces[1]);
            let actual = read(surfaces[1].texture());
            let difference = expected
                .iter()
                .zip(&actual)
                .map(|(a, b)| f64::from(a.abs_diff(*b)))
                .sum::<f64>()
                / expected.len() as f64;
            println!("{input:?}: average difference {difference:.3} of 255");
            assert!(difference < 1.0);
        }
    }

    /// The shader must give the same picture as the video processor, in every
    /// size the screen can have, and both report their time:
    /// `cargo test -p clipzy shader_matches -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a graphics card that can draw on NV12"]
    fn shader_matches_the_video_processor() {
        use super::*;
        use windows::Win32::Graphics::Direct3D11::*;

        let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
        for (input, output) in [
            ((1_128_u32, 634_u32), (1_280_u32, 720_u32)),
            ((1_280, 720), (1_280, 720)),
            ((1_920, 1_080), (1_920, 1_080)),
            ((1_920, 1_080), (1_280, 720)),
            ((2_560, 1_440), (1_920, 1_080)),
            ((3_840, 2_160), (1_920, 1_080)),
        ] {
            // Smooth colors, sharp edges and fine lines, as in a game.
            let pixels: Vec<u8> = (0..input.1)
                .flat_map(|y| (0..input.0).map(move |x| (x, y)))
                .flat_map(|(x, y)| {
                    let (u, v) = (x * 255 / input.0, y * 255 / input.1);
                    if (x / 40 + y / 40) % 5 == 0 {
                        let line = if (x + y) % 6 < 2 { 230 } else { 30 };
                        [line, line, line, 255]
                    } else {
                        let block = if (u / 16 + v / 16) % 2 == 0 { 200 } else { 40 };
                        [u as u8, v as u8, block, 255]
                    }
                })
                .collect();
            let shader =
                GpuNv12Converter::with_input_size(&device, &context, input, output.0, output.1, 60)
                    .unwrap();
            let mut processor =
                GpuNv12Converter::with_input_size(&device, &context, input, output.0, output.1, 60)
                    .unwrap();
            processor.shader = None;
            assert_eq!(shader.method(), "shader");
            assert_eq!(processor.method(), "video processor");

            let mut desc = shader.output_desc();
            (desc.Width, desc.Height) = input;
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: input.0 * 4,
                SysMemSlicePitch: 0,
            };
            let mut source = None;
            unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
            let source = source.unwrap();

            let mut pictures = Vec::new();
            let mut times = Vec::new();
            for converter in [&shader, &processor] {
                let surface = converter
                    .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                    .unwrap();
                for _ in 0..150 {
                    converter.convert_into(&source, &surface).unwrap();
                    converter.flush();
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
                times.push(converter.take_gpu_time());

                let mut desc = converter.output_desc();
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut staging = None;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                let (width, rows) = (output.0 as usize, output.1 as usize * 3 / 2);
                let mut picture = Vec::with_capacity(width * rows);
                unsafe {
                    device
                        .CreateTexture2D(&desc, None, Some(&mut staging))
                        .unwrap();
                    let staging = staging.unwrap();
                    context.CopyResource(&staging, surface.texture());
                    context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .unwrap();
                    for row in 0..rows {
                        let start = mapped
                            .pData
                            .cast::<u8>()
                            .add(row * mapped.RowPitch as usize);
                        picture.extend_from_slice(std::slice::from_raw_parts(start, width));
                    }
                    context.Unmap(&staging, 0);
                }
                pictures.push(picture);
            }
            let luma = (output.0 * output.1) as usize;
            let difference = |range: std::ops::Range<usize>| {
                let count = range.len() as f64;
                pictures[0][range.clone()]
                    .iter()
                    .zip(&pictures[1][range])
                    .map(|(a, b)| f64::from(a.abs_diff(*b)))
                    .sum::<f64>()
                    / count
            };
            // Average step between neighbours: lower means a softer picture.
            let sharpness = |picture: &[u8]| {
                picture[..luma]
                    .windows(2)
                    .map(|pair| f64::from(pair[0].abs_diff(pair[1])))
                    .sum::<f64>()
                    / luma as f64
            };
            let (brightness, color) = (difference(0..luma), difference(luma..luma * 3 / 2));
            println!(
                "{input:?} -> {output:?}: brightness differs {brightness:.2}, color {color:.2}; \
                 sharpness {:.2} / {:.2}; GPU {:.3} / {:.3} ms ({} samples)",
                sharpness(&pictures[0]),
                sharpness(&pictures[1]),
                times[0].average_ms,
                times[1].average_ms,
                times[0].samples,
            );
            assert!(times[0].samples > 0);
            assert!(brightness < 1.0 && color < 1.5);
        }
    }

    #[test]
    fn pool_rejects_zero_capacity() {
        assert!(GpuNv12PoolLedger::new(0).is_err());
    }
}

/// D3D11 BGRA8 -> NV12 converter. It also scales when the source and
/// the output have different sizes, in the same GPU pass. The default `convert` path keeps
/// its existing reusable output texture for the readback pipeline;
/// diagnostic or asynchronous consumers can allocate independent destinations
/// with `create_surface` and write into them with `convert_into`.
pub struct GpuNv12Converter {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_texture: ID3D11Texture2D,
    output_desc: D3D11_TEXTURE2D_DESC,
    output_view: ID3D11VideoProcessorOutputView,
    output_planes: Option<Nv12Planes>,
    /// Converts with less work than the video processor, where the card can.
    shader: Option<Nv12Shader>,
    shader_failed: AtomicBool,
    timer: Mutex<Option<GpuStepTimer>>,
    input_size: (u32, u32),
    fps: u32,
}

/// Keeps other threads out of a Direct3D context during a group of commands.
struct ContextLock(Option<ID3D11Multithread>);

impl ContextLock {
    fn new(context: &ID3D11DeviceContext) -> Self {
        let lock = context.cast::<ID3D11Multithread>().ok();
        if let Some(lock) = lock.as_ref() {
            // SAFETY: balanced by `drop`. Without multithread protection this
            // does nothing, and then only one thread uses the context.
            unsafe { lock.Enter() };
        }
        Self(lock)
    }
}

impl Drop for ContextLock {
    fn drop(&mut self) {
        if let Some(lock) = self.0.as_ref() {
            // SAFETY: entered by `new` on this same thread.
            unsafe { lock.Leave() };
        }
    }
}

/// Lets a test measure the video processor.
fn video_processor_forced() -> bool {
    cfg!(test) && std::env::var_os("CLIPZY_TEST_VIDEO_PROCESSOR").is_some()
}

/// One independently allocated NV12 output surface for asynchronous consumers.
/// The texture and its processor output view are kept together so a caller can
/// submit the texture to Media Foundation without the converter ever reusing it.
pub struct GpuNv12Surface {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    planes: Option<Nv12Planes>,
}

impl GpuNv12Surface {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

/// Lifecycle states for one slot in the diagnostic bounded NV12 surface pool.
/// A slot is never returned to `Free` by input acceptance or input-credit events;
/// only a PTS-matched, completed MFT ProcessOutput may release it. Encoders that
/// keep input samples (AMD) must also have released theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuSurfaceSlotState {
    Free,
    Converting,
    ReadyForMft {
        timestamp_100ns: i64,
    },
    SubmittedToMft {
        timestamp_100ns: i64,
    },
    /// The output is complete, but the MFT has not let go of its input sample.
    HeldByMft {
        timestamp_100ns: i64,
    },
    Quarantined,
}

/// CPU-side ownership ledger for a bounded collection of GPU surfaces.
/// The actual D3D11 textures remain owned by the WGC capture handler.
#[derive(Debug)]
pub struct GpuNv12PoolLedger {
    states: Vec<GpuSurfaceSlotState>,
    acquisition_counts: Vec<u64>,
    reuse_counts: Vec<u64>,
    high_watermark: usize,
    released_count: u64,
    next_acquisition_index: usize,
    /// Frames replaced while they waited; the encoder worker skips them when
    /// their command reaches it.
    replaced: Vec<(usize, i64)>,
    last_submitted_timestamp_100ns: Option<i64>,
}

/// A waiting frame gave up its slot to a newer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuSurfaceReplacement {
    pub slot: usize,
    /// Time left without a frame in the clip where the replaced one was.
    pub remaining_gap_100ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuNv12PoolSnapshot {
    pub capacity: usize,
    pub free_slots: usize,
    pub busy_slots: usize,
    pub quarantined_slots: usize,
    pub high_watermark: usize,
    pub acquisition_counts: Vec<u64>,
    pub reuse_counts: Vec<u64>,
    pub released_count: u64,
}

impl GpuNv12PoolLedger {
    pub fn new(capacity: usize) -> Result<Self, String> {
        if capacity == 0 {
            return Err("GPU surface pool capacity must be greater than zero".to_owned());
        }
        Ok(Self {
            states: vec![GpuSurfaceSlotState::Free; capacity],
            acquisition_counts: vec![0; capacity],
            reuse_counts: vec![0; capacity],
            high_watermark: 0,
            released_count: 0,
            next_acquisition_index: 0,
            replaced: Vec::new(),
            last_submitted_timestamp_100ns: None,
        })
    }

    /// Non-blocking slot acquisition. Returns `None` when all slots are busy
    /// or quarantined; capture must drop the frame instead of waiting.
    pub fn try_acquire(&mut self) -> Option<usize> {
        // Round-robin selection prevents a quickly recycled low-index slot
        // from starving the remaining surfaces when the MFT has low latency.
        let capacity = self.states.len();
        let index = (0..capacity)
            .map(|offset| (self.next_acquisition_index + offset) % capacity)
            .find(|&candidate| self.states[candidate] == GpuSurfaceSlotState::Free)?;
        self.next_acquisition_index = (index + 1) % capacity;
        if self.acquisition_counts[index] > 0 {
            self.reuse_counts[index] = self.reuse_counts[index].saturating_add(1);
        }
        self.acquisition_counts[index] = self.acquisition_counts[index].saturating_add(1);
        self.states[index] = GpuSurfaceSlotState::Converting;
        self.high_watermark = self.high_watermark.max(self.busy_slot_count());
        Some(index)
    }

    /// Makes room for the frame at `timestamp_100ns` when every slot is busy.
    ///
    /// Discarding each new frame until the encoder recovers leaves one long
    /// pause in the clip. This replaces instead the waiting frame whose absence
    /// is least visible: the one with the closest neighbours. The same number of
    /// frames is lost, spread over the whole wait. `None` means that discarding
    /// the new frame leaves the smaller gap, or that nothing can be replaced.
    ///
    /// The returned slot is `Converting`, exactly as after `try_acquire`.
    pub fn try_replace_waiting(&mut self, timestamp_100ns: i64) -> Option<GpuSurfaceReplacement> {
        let mut waiting: Vec<(i64, usize)> = self
            .states
            .iter()
            .enumerate()
            .filter_map(|(slot, state)| match *state {
                GpuSurfaceSlotState::ReadyForMft { timestamp_100ns } => {
                    Some((timestamp_100ns, slot))
                }
                _ => None,
            })
            .collect();
        waiting.sort_unstable();
        let newest_waiting = waiting.last()?.0;
        // If the new frame is discarded, the next one arrives about one more
        // interval later.
        let gap_without_new_frame = timestamp_100ns
            .saturating_sub(newest_waiting)
            .saturating_mul(2);

        let (remaining_gap_100ns, index) = (0..waiting.len())
            .filter_map(|index| {
                // The first frame of the session anchors the timeline.
                let before = match index.checked_sub(1) {
                    Some(previous) => waiting[previous].0,
                    None => self.last_submitted_timestamp_100ns?,
                };
                let after = waiting
                    .get(index + 1)
                    .map_or(timestamp_100ns, |next| next.0);
                Some((after.saturating_sub(before), index))
            })
            .min()?;
        if remaining_gap_100ns >= gap_without_new_frame {
            return None;
        }

        let (replaced_timestamp, slot) = waiting[index];
        self.replaced.push((slot, replaced_timestamp));
        self.states[slot] = GpuSurfaceSlotState::Converting;
        Some(GpuSurfaceReplacement {
            slot,
            remaining_gap_100ns,
        })
    }

    /// Called by the encoder worker when it takes a frame from its queue.
    /// `Ok(false)` means the frame was replaced and must be skipped. After
    /// `Ok(true)` the frame can no longer be replaced.
    pub fn claim_for_encoder(&mut self, slot: usize, timestamp_100ns: i64) -> Result<bool, String> {
        if let Some(index) = self
            .replaced
            .iter()
            .position(|frame| *frame == (slot, timestamp_100ns))
        {
            self.replaced.swap_remove(index);
            return Ok(false);
        }
        self.mark_submitted(slot, timestamp_100ns)?;
        Ok(true)
    }

    pub fn mark_ready(&mut self, slot: usize, timestamp_100ns: i64) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        if *state != GpuSurfaceSlotState::Converting {
            return Err(format!(
                "GPU surface slot {slot} cannot become ready from state {state:?}"
            ));
        }
        *state = GpuSurfaceSlotState::ReadyForMft { timestamp_100ns };
        Ok(())
    }

    pub fn mark_submitted(&mut self, slot: usize, timestamp_100ns: i64) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        match *state {
            GpuSurfaceSlotState::ReadyForMft {
                timestamp_100ns: ready_timestamp,
            } if ready_timestamp == timestamp_100ns => {
                *state = GpuSurfaceSlotState::SubmittedToMft { timestamp_100ns };
                self.last_submitted_timestamp_100ns = Some(timestamp_100ns);
                Ok(())
            }
            other => Err(format!(
                "GPU surface slot {slot} cannot be submitted for PTS {timestamp_100ns}; current state is {other:?}"
            )),
        }
    }

    /// Cancel a ready-but-not-yet-submitted frame when the encoder's
    /// bounded command queue rejects it. This is safe because ProcessInput has
    /// not been called, so the MFT has never observed the surface.
    pub fn cancel_ready_submission(
        &mut self,
        slot: usize,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        match *state {
            GpuSurfaceSlotState::ReadyForMft {
                timestamp_100ns: ready_timestamp,
            } if ready_timestamp == timestamp_100ns => {
                *state = GpuSurfaceSlotState::Free;
                Ok(())
            }
            other => Err(format!(
                "GPU surface slot {slot} cannot cancel ready PTS {timestamp_100ns}; current state is {other:?}"
            )),
        }
    }

    /// Release only the exact slot/PTS pair whose output has completed.
    pub fn release_matched_output(
        &mut self,
        slot: usize,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        let state = self
            .states
            .get(slot)
            .copied()
            .ok_or_else(|| format!("GPU surface pool slot index {slot} is out of range"))?;
        match state {
            GpuSurfaceSlotState::SubmittedToMft {
                timestamp_100ns: submitted_timestamp,
            } if submitted_timestamp == timestamp_100ns => {
                self.states[slot] = GpuSurfaceSlotState::Free;
                self.released_count += 1;
                Ok(())
            }
            other => Err(format!(
                "GPU surface slot {slot} cannot be released by output PTS {timestamp_100ns}; current state is {other:?}"
            )),
        }
    }

    /// The output of this slot is complete, but the encoder may still hold its
    /// input sample; `release_held_sample` frees the slot.
    pub fn hold_matched_output(&mut self, slot: usize, timestamp_100ns: i64) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        if *state != (GpuSurfaceSlotState::SubmittedToMft { timestamp_100ns }) {
            return Err(format!(
                "GPU surface slot {slot} cannot wait for its sample at PTS {timestamp_100ns}; current state is {state:?}"
            ));
        }
        *state = GpuSurfaceSlotState::HeldByMft { timestamp_100ns };
        Ok(())
    }

    /// Nothing uses the input sample of this slot any more. Ignored after a
    /// failure, when the slot is already quarantined.
    pub fn release_held_sample(&mut self, slot: usize, timestamp_100ns: i64) {
        if let Some(state) = self.states.get_mut(slot)
            && *state == (GpuSurfaceSlotState::HeldByMft { timestamp_100ns })
        {
            *state = GpuSurfaceSlotState::Free;
            self.released_count += 1;
        }
    }

    /// Whether the encoder keeps so many finished samples that capture is about
    /// to run out of surfaces.
    pub fn held_samples_starve_capture(&self) -> bool {
        let held = self
            .states
            .iter()
            .filter(|state| matches!(state, GpuSurfaceSlotState::HeldByMft { .. }))
            .count();
        held * 2 >= self.states.len()
    }

    pub fn quarantine(&mut self, slot: usize) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        *state = GpuSurfaceSlotState::Quarantined;
        Ok(())
    }

    /// Permanently quarantine every non-free slot after an encoder/capture
    /// failure. A slot with uncertain GPU/MFT ownership must never be reused.
    /// Returns the number of slots newly quarantined by this operation.
    pub fn quarantine_busy_slots(&mut self) -> usize {
        let mut quarantined = 0usize;
        for state in &mut self.states {
            if *state != GpuSurfaceSlotState::Free && *state != GpuSurfaceSlotState::Quarantined {
                *state = GpuSurfaceSlotState::Quarantined;
                quarantined = quarantined.saturating_add(1);
            }
        }
        quarantined
    }

    pub fn snapshot(&self) -> GpuNv12PoolSnapshot {
        let free_slots = self
            .states
            .iter()
            .filter(|state| **state == GpuSurfaceSlotState::Free)
            .count();
        let quarantined_slots = self
            .states
            .iter()
            .filter(|state| **state == GpuSurfaceSlotState::Quarantined)
            .count();
        GpuNv12PoolSnapshot {
            capacity: self.states.len(),
            free_slots,
            busy_slots: self
                .states
                .len()
                .saturating_sub(free_slots + quarantined_slots),
            quarantined_slots,
            high_watermark: self.high_watermark,
            acquisition_counts: self.acquisition_counts.clone(),
            reuse_counts: self.reuse_counts.clone(),
            released_count: self.released_count,
        }
    }

    fn busy_slot_count(&self) -> usize {
        self.states
            .iter()
            .filter(|state| **state != GpuSurfaceSlotState::Free)
            .count()
    }

    fn slot_state_mut(&mut self, slot: usize) -> Result<&mut GpuSurfaceSlotState, String> {
        self.states
            .get_mut(slot)
            .ok_or_else(|| format!("GPU surface pool slot index {slot} is out of range"))
    }
}

impl GpuNv12Converter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        Self::with_input_size(device, context, (width, height), width, height, fps)
    }

    /// Like `new`, for source images of another size.
    pub fn with_input_size(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input_size: (u32, u32),
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!(
                "BGRA-to-NV12 conversion requires non-zero even dimensions; received {width}x{height}"
            ));
        }
        if input_size.0 == 0 || input_size.1 == 0 {
            return Err("BGRA-to-NV12 conversion requires a non-empty source".to_owned());
        }

        let video_device: ID3D11VideoDevice = device.cast().map_err(|error| {
            format!("The capture D3D11 device does not expose a video device: {error}")
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|error| {
            format!("The capture D3D11 context does not expose a video context: {error}")
        })?;
        if fps == 0 {
            return Err("BGRA-to-NV12 conversion requires a positive frame rate".to_owned());
        }
        let frame_rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: frame_rate,
            InputWidth: input_size.0,
            InputHeight: input_size.1,
            OutputFrameRate: frame_rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&content) }.map_err(|error| {
                format!("Could not create BGRA-to-NV12 video processor enumerator: {error}")
            })?;

        let bgra_support =
            unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
                .map_err(|error| format!("Could not query BGRA input support: {error}"))?;
        if bgra_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 {
            return Err(format!(
                "D3D11 video processor does not support BGRA input (flags {bgra_support:#x})"
            ));
        }

        let nv12_support = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }
            .map_err(|error| format!("Could not query NV12 output support: {error}"))?;
        if nv12_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            return Err(format!(
                "D3D11 video processor does not support NV12 output (flags {nv12_support:#x})"
            ));
        }

        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|error| format!("Could not create BGRA-to-NV12 video processor: {error}"))?;
        let output_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output_texture = None;
        unsafe { device.CreateTexture2D(&output_desc, None, Some(&mut output_texture)) }
            .map_err(|error| format!("Could not allocate the NV12 output texture: {error}"))?;
        let output_texture =
            output_texture.ok_or_else(|| "D3D11 returned no NV12 output texture".to_owned())?;

        let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &output_texture,
                &enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|error| format!("Could not create the NV12 output view: {error}"))?;
        let output_view =
            output_view.ok_or_else(|| "D3D11 returned no NV12 output view".to_owned())?;

        // The desktop is full-range RGB, which is the all-zero description.
        let source_color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        // The encoded stream declares BT.709 studio range, the convention every
        // player assumes for HD video. The default output matrix is BT.601.
        let output_color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: COLOR_SPACE_BT709_MATRIX | COLOR_SPACE_STUDIO_RANGE,
        };
        let rectangle = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &source_color_space);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output_color_space);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&rectangle as *const RECT),
            );
            video_context.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&rectangle as *const RECT),
            );
        }

        let shader = match Nv12Shader::new(device, context, input_size, (width, height)) {
            _ if video_processor_forced() => None,
            Ok(shader) => Some(shader),
            Err(error) => {
                tracing::info!(%error, "The video processor converts the screen images");
                None
            }
        };
        let output_planes = shader
            .as_ref()
            .and_then(|_| Nv12Planes::new(device, &output_texture).ok());

        Ok(Self {
            output_planes,
            shader,
            shader_failed: AtomicBool::new(false),
            timer: Mutex::new(GpuStepTimer::new(device, context)),
            device: device.clone(),
            device_context: context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            output_texture,
            output_desc,
            output_view,
            input_size,
            fps,
        })
    }

    pub fn accepts_input(&self, width: u32, height: u32) -> bool {
        self.input_size == (width, height)
    }

    /// The same conversion for source images of another size. `surfaces` keep
    /// their textures and get the output views the new converter needs.
    pub fn resized_input(
        &self,
        input_size: (u32, u32),
        surfaces: &mut [GpuNv12Surface],
    ) -> Result<Self, String> {
        let converter = Self::with_input_size(
            &self.device,
            &self.device_context,
            input_size,
            self.output_desc.Width,
            self.output_desc.Height,
            self.fps,
        )?;
        let views = surfaces
            .iter()
            .map(|surface| converter.create_output_view(&surface.texture))
            .collect::<Result<Vec<_>, _>>()?;
        for (surface, view) in surfaces.iter_mut().zip(views) {
            surface.output_view = view;
        }
        Ok(converter)
    }

    pub fn output_texture(&self) -> &ID3D11Texture2D {
        &self.output_texture
    }

    pub fn output_desc(&self) -> D3D11_TEXTURE2D_DESC {
        self.output_desc
    }

    /// Allocate an independent NV12 surface with caller-selected bind flags.
    /// RENDER_TARGET is always included because the video processor writes to it.
    pub fn create_surface(&self, bind_flags: u32) -> Result<GpuNv12Surface, String> {
        let mut desc = self.output_desc;
        desc.BindFlags = bind_flags | D3D11_BIND_RENDER_TARGET.0 as u32;
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(
            |error| format!("Could not allocate an independent NV12 output surface: {error}"),
        )?;
        let texture = texture
            .ok_or_else(|| "D3D11 returned no independent NV12 output surface".to_owned())?;
        let output_view = self.create_output_view(&texture)?;
        // Without planes the video processor converts into this surface.
        let planes = Nv12Planes::new(&self.device, &texture)
            .inspect_err(|error| tracing::debug!(%error, "This card cannot draw on NV12"))
            .ok();
        Ok(GpuNv12Surface {
            texture,
            output_view,
            planes,
        })
    }

    fn create_output_view(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView, String> {
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        // SAFETY: the texture, enumerator and descriptor are valid and compatible.
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                texture,
                &self.enumerator,
                &view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|error| {
            format!("Could not create an output view for an independent NV12 surface: {error}")
        })?;
        output_view.ok_or_else(|| {
            "D3D11 returned no output view for an independent NV12 surface".to_owned()
        })
    }

    /// Copies an already converted image into another surface.
    pub fn copy_surface(&self, source: &GpuNv12Surface, destination: &GpuNv12Surface) {
        // SAFETY: both textures were created by `create_surface` with the same
        // size, format and device.
        unsafe {
            self.device_context
                .CopyResource(&destination.texture, &source.texture)
        };
    }
    /// Convert one BGRA source frame into the converter's output.
    pub fn convert(&self, source: &ID3D11Texture2D) -> Result<(), String> {
        self.convert_with_output_view(source, &self.output_view, self.output_planes.as_ref())
    }

    /// Convert one BGRA source frame into an independent destination surface.
    pub fn convert_into(
        &self,
        source: &ID3D11Texture2D,
        destination: &GpuNv12Surface,
    ) -> Result<(), String> {
        self.convert_with_output_view(
            source,
            &destination.output_view,
            destination.planes.as_ref(),
        )
    }

    /// How the images are converted, for the log.
    pub fn method(&self) -> &'static str {
        if self.shader.is_some()
            && self.output_planes.is_some()
            && !self.shader_failed.load(Ordering::Relaxed)
        {
            "shader"
        } else {
            "video processor"
        }
    }

    /// Work of the graphics card per conversion since the last call.
    pub fn take_gpu_time(&self) -> GpuStepTime {
        self.timer
            .lock()
            .as_mut()
            .map(GpuStepTimer::take)
            .unwrap_or_default()
    }

    /// Submit queued video-processor commands before another consumer uses them.
    pub fn flush(&self) {
        unsafe { self.device_context.Flush() };
    }

    fn convert_with_output_view(
        &self,
        source: &ID3D11Texture2D,
        output_view: &ID3D11VideoProcessorOutputView,
        planes: Option<&Nv12Planes>,
    ) -> Result<(), String> {
        let _lock = ContextLock::new(&self.device_context);
        let mut timer = self.timer.lock();
        if let Some(timer) = timer.as_mut() {
            timer.begin();
        }
        let result = self.queue_conversion(source, output_view, planes);
        if let Some(timer) = timer.as_mut() {
            timer.end();
        }
        result
    }

    fn queue_conversion(
        &self,
        source: &ID3D11Texture2D,
        output_view: &ID3D11VideoProcessorOutputView,
        planes: Option<&Nv12Planes>,
    ) -> Result<(), String> {
        if let (Some(shader), Some(planes), false) = (
            self.shader.as_ref(),
            planes,
            self.shader_failed.load(Ordering::Relaxed),
        ) {
            match shader.draw(source, planes) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(%error, "The video processor converts the screen images from now on");
                    self.shader_failed.store(true, Ordering::Relaxed);
                }
            }
        }
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|error| {
            format!("Could not create BGRA input view for NV12 conversion: {error}")
        })?;
        let input_view = input_view
            .ok_or_else(|| "D3D11 returned no BGRA input view for NV12 conversion".to_owned())?;
        let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL::from(true),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        }];
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, output_view, 0, &streams)
        };
        for stream in streams {
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
        }
        result.map_err(|error| format!("GPU BGRA-to-NV12 VideoProcessorBlt failed: {error}"))
    }
}
