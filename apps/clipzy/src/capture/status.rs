//! The line that goes to the log every few seconds.

use std::{sync::atomic::Ordering, time::Instant};

use super::{
    CaptureStats, RollingBufferCapture, cadence::IDLE_REPEAT_SAFETY_LAG_100NS,
    readback::ReusableStagingReadback, source::ScreenFrame,
};
use crate::gpu_scaler::GpuNv12Converter;

impl RollingBufferCapture {
    pub(super) fn log_status(&mut self, frame: &dyn ScreenFrame, frame_number: u64, now: Instant) {
        let size = frame.desc();
        let (width, height) = (size.Width & !1, size.Height & !1);
        let heartbeat_elapsed_seconds = now
            .saturating_duration_since(self.last_status_at)
            .as_secs_f64()
            .max(0.001);
        self.last_status_at = now;
        let (heartbeat_source_max_gap_ms, heartbeat_submitted_max_gap_ms) =
            self.source_cadence.take_heartbeat_maximum_intervals_ms();
        let source_cadence = &self.source_cadence;
        let encoder_stats = self.encoder.stats();
        let encoder_recent_accepted_rate_fps = encoder_stats
            .accepted_frames
            .saturating_sub(self.last_status_encoder_accepted_frames)
            as f64
            / heartbeat_elapsed_seconds;
        let encoder_recent_output_rate_fps = encoder_stats
            .output_samples
            .saturating_sub(self.last_status_encoder_output_samples)
            as f64
            / heartbeat_elapsed_seconds;
        self.last_status_encoder_accepted_frames = encoder_stats.accepted_frames;
        self.last_status_encoder_output_samples = encoder_stats.output_samples;
        let (pacer_recent_accepted, pacer_recent_dropped) =
            self.source_cadence.recent_pacer_decision_counts();
        let pacer_recent_total = pacer_recent_accepted.saturating_add(pacer_recent_dropped);
        let pacer_recent_drop_percent = if pacer_recent_total == 0 {
            0.0
        } else {
            pacer_recent_dropped as f64 * 100.0 / pacer_recent_total as f64
        };
        let gpu_pool_snapshot = self
            .gpu_pool_ledger
            .as_ref()
            .map(|ledger| ledger.lock().snapshot());
        let video_memory = crate::hardware_diagnostics::video_memory_usage(frame.device());
        let copy_gpu_time = frame.take_copy_gpu_time();
        let converter = self.gpu_nv12_converter.as_ref();
        let convert_gpu_time = converter
            .map(GpuNv12Converter::take_gpu_time)
            .unwrap_or_default();
        let readback_completed = self.stats.readback_completed_frames.load(Ordering::Relaxed);
        let handoff_frames = self.stats.encoder_handoff_frames.load(Ordering::Relaxed);
        let capture_elapsed_seconds = self.session_started.elapsed().as_secs_f64().max(0.001);
        let buffer = self.buffer.lock();
        tracing::info!(
            frame_number,
            width,
            height,
            capture_method = frame.method(),
            screen_updates_missed = frame.missed_updates(),
            screen_compose_wait_avg_ms = frame.waits().compose.average_ms(),
            screen_compose_wait_max_ms = frame.waits().compose.longest_ms(),
            screen_deliver_wait_avg_ms = frame.waits().deliver.average_ms(),
            screen_deliver_wait_max_ms = frame.waits().deliver.longest_ms(),
            gpu_screen_copy_avg_ms = copy_gpu_time.average_ms,
            gpu_screen_copy_max_ms = copy_gpu_time.longest_ms,
            gpu_convert_method = converter.map(GpuNv12Converter::method),
            gpu_convert_samples = convert_gpu_time.samples,
            gpu_convert_avg_ms = convert_gpu_time.average_ms,
            gpu_convert_max_ms = convert_gpu_time.longest_ms,
            encoder_backend = %self.encoder_backend,
            gpu_surface_capture_requested = self.gpu_surface_requested,
            gpu_surface_capture_enabled = self.gpu_surface_enabled,
            warp_cpu_map_copy_frames = self.stats.warp_cpu_map_copy_frames.load(Ordering::Relaxed),
            warp_cpu_map_copy_avg_ms = CaptureStats::average_ms(
                &self.stats.warp_cpu_map_copy_ns_total,
                self.stats.warp_cpu_map_copy_frames.load(Ordering::Relaxed),
            ),
            warp_cpu_map_copy_max_ms = CaptureStats::maximum_ms(&self.stats.warp_cpu_map_copy_ns_max),
            gop_count = buffer.segment_count(),
            latest_gop_end_ms = ?buffer.latest_end_ms(),
            ram_bytes = buffer.memory_bytes(),
            disk_bytes = buffer.disk_bytes(),
            video_memory_used_mib = video_memory.map(|memory| memory.used_mib),
            video_memory_budget_mib = video_memory.map(|memory| memory.budget_mib),
            video_memory_shared_used_mib = video_memory.map(|memory| memory.shared_used_mib),
            pending_readbacks = self
                .readback
                .as_ref()
                .map_or(0, ReusableStagingReadback::pending_len),
            capture_frames_discarded = self.frames_dropped,
            late_source_timestamp_drops = self.late_source_timestamp_drops,
            gpu_surface_pool_empty_drops = self.gpu_surface_pool_empty_drops,
            gpu_surface_replaced_frames = self.gpu_surface_replaced_frames,
            encoder_submit_rejected_drops = self.encoder_submit_rejected_drops,
            backend_transition_drops = self.backend_transition_drops,
            idle_repeat_frames_attempted = self.idle_repeat_frames_attempted,
            idle_repeat_frames_deferred_backpressure = self
                .idle_repeat_frames_deferred_backpressure,
            idle_repeat_safety_lag_ms = IDLE_REPEAT_SAFETY_LAG_100NS as f64 / 10_000.0,
            paced_frames_accepted = self.paced_frames_accepted,
            paced_frames_dropped = self.paced_frames_dropped,
            pacer_recent_accepted = pacer_recent_accepted,
            pacer_recent_dropped = pacer_recent_dropped,
            pacer_recent_drop_percent = pacer_recent_drop_percent,
            pacer_recent_accepted_rate_fps =
                self.source_cadence.recent_pacer_accepted_fps(),
            heartbeat_source_max_gap_ms,
            heartbeat_submitted_max_gap_ms,
            repeated_source_timestamps = self.timestamp_smoother.repeated_timestamps,
            repeated_source_same_image = self.timestamp_smoother.same_image_repeats,
            retimed_source_frames = self.timestamp_smoother.retimed_frames,
            gpu_surface_pool_free_slots = gpu_pool_snapshot
                .as_ref()
                .map_or(0, |pool| pool.free_slots),
            gpu_surface_pool_busy_slots = gpu_pool_snapshot
                .as_ref()
                .map_or(0, |pool| pool.busy_slots),
            gpu_surface_pool_high_watermark = gpu_pool_snapshot
                .as_ref()
                .map_or(0, |pool| pool.high_watermark),
            encoder_queue_full_drops = encoder_stats.queue_full_drops,
            readback_drops = self.readback_frames_dropped,
            wgc_source_timestamp_fps = source_cadence.observed_fps(),
            wgc_source_recent_fps = source_cadence.recent_source_fps(),
            wgc_source_recent_max_interval_ms =
                source_cadence.recent_source_maximum_interval_ms(),
            wgc_source_average_interval_ms = source_cadence.average_interval_ms(),
            wgc_source_maximum_interval_ms = source_cadence.maximum_interval_ms(),
            wgc_callback_fps = source_cadence.callback_fps(),
            wgc_callback_recent_fps = source_cadence.recent_callback_fps(),
            wgc_callback_recent_max_interval_ms =
                source_cadence.recent_callback_maximum_interval_ms(),
            wgc_callback_average_interval_ms = source_cadence.average_callback_interval_ms(),
            wgc_callback_maximum_interval_ms = source_cadence.maximum_callback_interval_ms(),
            wgc_intervals_over_1_5x = source_cadence.intervals_over_1_5x_target,
            wgc_intervals_over_2x = source_cadence.intervals_over_2x_target,
            readback_submitted = self.stats.readback_submitted_frames.load(Ordering::Relaxed),
            readback_completed,
            readback_completion_rate_fps = readback_completed as f64 / capture_elapsed_seconds,
            readback_ring_full_drops = self.stats.readback_ring_full_drops.load(Ordering::Relaxed),
            wgc_callback_work_avg_ms = CaptureStats::average_ms(
                &self.stats.readback_callback_ns_total,
                frame_number,
            ),
            wgc_callback_work_max_ms = CaptureStats::maximum_ms(
                &self.stats.readback_callback_ns_max,
            ),
            readback_enqueue_to_observed_ready_age_avg_ms = CaptureStats::average_ms(
                &self.stats.readback_ready_age_ns_total,
                readback_completed,
            ),
            readback_enqueue_to_observed_ready_age_max_ms = CaptureStats::maximum_ms(
                &self.stats.readback_ready_age_ns_max,
            ),
            gpu_copyresource_timestamp_avg_ms = CaptureStats::average_ms(
                &self.stats.gpu_copy_duration_ns_total,
                self.stats.gpu_copy_timing_samples.load(Ordering::Relaxed),
            ),
            gpu_copyresource_timestamp_max_ms = CaptureStats::maximum_ms(
                &self.stats.gpu_copy_duration_ns_max,
            ),
            gpu_copy_timestamp_samples = self.stats.gpu_copy_timing_samples.load(Ordering::Relaxed),
            gpu_copy_timestamp_invalid_samples = self.stats.gpu_copy_timing_invalid_samples.load(Ordering::Relaxed),
            gpu_copy_timestamp_slots_available = self.readback
                .as_ref()
                .map_or(0, ReusableStagingReadback::gpu_timing_slots_available),
            d3d11_map_avg_ms = CaptureStats::average_ms(
                &self.stats.readback_map_ns_total,
                readback_completed,
            ),
            d3d11_map_max_ms = CaptureStats::maximum_ms(
                &self.stats.readback_map_ns_max,
            ),
            cpu_copy_unmap_avg_ms = CaptureStats::average_ms(
                &self.stats.readback_cpu_copy_ns_total,
                readback_completed,
            ),
            cpu_copy_unmap_max_ms = CaptureStats::maximum_ms(
                &self.stats.readback_cpu_copy_ns_max,
            ),
            encoder_handoff_avg_ms = CaptureStats::average_ms(
                &self.stats.encoder_handoff_time_ns_total,
                handoff_frames,
            ),
            encoder_handoff_max_ms = CaptureStats::maximum_ms(
                &self.stats.encoder_handoff_time_ns_max,
            ),
            encoder_accepted = encoder_stats.accepted_frames,
            encoder_accepted_rate_fps = encoder_stats.accepted_frames as f64
                / capture_elapsed_seconds,
            encoder_recent_accepted_rate_fps = encoder_recent_accepted_rate_fps,
            encoder_recent_output_rate_fps = encoder_recent_output_rate_fps,
            encoder_worker_started = encoder_stats.worker_frames_started,
            encoder_worker_start_rate_fps = encoder_stats.worker_frames_started as f64
                / capture_elapsed_seconds,
            mft_output_sample_rate_fps = encoder_stats.output_samples as f64
                / capture_elapsed_seconds,
            encoder_queue_capacity = self.encoder.input_queue_capacity(),
            encoder_queue_depth = encoder_stats.queue_depth,
            encoder_queue_depth_max = encoder_stats.queue_depth_maximum,
            encoder_queue_wait_avg_ms = encoder_stats.queue_wait_average_ms,
            encoder_queue_wait_max_ms = encoder_stats.queue_wait_maximum_ms,
            mft_input_credit_wait_avg_ms = encoder_stats.input_credit_wait_average_ms,
            mft_input_credit_wait_max_ms = encoder_stats.input_credit_wait_maximum_ms,
            encoder_prepare_avg_ms = encoder_stats.frame_prepare_average_ms,
            encoder_prepare_max_ms = encoder_stats.frame_prepare_maximum_ms,
            mft_process_input_avg_ms = encoder_stats.process_input_average_ms,
            mft_process_input_max_ms = encoder_stats.process_input_maximum_ms,
            mft_output_avg_ms = encoder_stats.output_process_average_ms,
            mft_output_max_ms = encoder_stats.output_process_maximum_ms,
            mft_output_calls = encoder_stats.output_process_calls,
            mft_output_samples = encoder_stats.output_samples,
            mft_output_bytes = encoder_stats.output_bytes,
            "Capture status"
        );
    }
}
