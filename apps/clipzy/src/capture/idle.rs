//! What is needed to repeat the last image while the screen does not change.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    RollingBufferCapture,
    cadence::{
        idle_repeat_submission_count, idle_repeat_target_timestamp_100ns,
        newly_deferred_repeat_count, repeat_schedule,
    },
    gpu_route::GpuFrameSource,
    readback::ReadbackFrame,
};
use crate::nv12_buffer::PooledNv12Buffer;

/// WGC only delivers a frame when something on screen changes. After this much
/// silence the last frame is repeated at the configured frame rate so the
/// encoder timeline keeps moving and GOPs (which close by frame count) finish.
const IDLE_REPEAT_START_AFTER: Duration = Duration::from_millis(250);

/// Last frame handed to the encoder, kept (shared, not copied) so it can be
/// repeated while the screen is static.
pub(super) struct RepeatableFrame {
    pub(super) bgra: Option<Arc<Vec<u8>>>,
    pub(super) nv12: Option<Arc<PooledNv12Buffer>>,
    /// With the GPU-surface encoder, pool slot of that frame. Its picture stays
    /// there until a newer frame takes the slot and becomes the last one.
    pub(super) gpu_slot: Option<usize>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) row_pitch: u32,
}

#[derive(Default)]
pub(super) struct IdleRepeat {
    /// Last time WGC called back, accepted by the pacer or not.
    pub(super) last_callback_at: Option<Instant>,
    /// Maps wall-clock time to the WGC source clock: the callback instant and
    /// the source timestamp of the frame delivered at it.
    pub(super) anchor_instant: Option<Instant>,
    pub(super) anchor_source_timestamp_100ns: i64,
    pub(super) last_frame: Option<RepeatableFrame>,
    /// Source-clock timestamp of the last frame handed to the encoder (real or
    /// repeated). The encoder requires strictly increasing timestamps.
    pub(super) last_submitted_source_timestamp_100ns: Option<i64>,
    /// Newest repeated image that the busy encoder made clipzy skip, so that it is
    /// counted once.
    pub(super) last_backpressure_deferred_timestamp_100ns: Option<i64>,
    pub(super) repeating: bool,
    pub(super) repeated_in_streak: u64,
    pub(super) late_frames_dropped: u64,
    pub(super) disabled: bool,
}

impl IdleRepeat {
    pub(super) fn note_callback(&mut self, at: Instant, source_timestamp_100ns: i64) {
        if self.repeating {
            tracing::info!(
                repeated_frames = self.repeated_in_streak,
                "The screen is moving again"
            );
            self.repeating = false;
            self.repeated_in_streak = 0;
        }
        self.last_callback_at = Some(at);
        self.anchor_instant = Some(at);
        self.anchor_source_timestamp_100ns = source_timestamp_100ns;
    }
}

impl RollingBufferCapture {
    /// Windows sends an image only when the screen changes. On a still screen this
    /// delivers the images still being copied and then repeats the last one, so that
    /// the encoder keeps going and a clip can always be saved.
    pub(super) fn idle_tick(&mut self, now: Instant) -> Result<(), String> {
        if self.gpu_surface_requested && self.poll_encoder()? {
            // The encoder was replaced; wait for a new image.
            return Ok(());
        }
        if self.idle.disabled {
            return Ok(());
        }
        let Some(last_callback_at) = self.idle.last_callback_at else {
            return Ok(());
        };
        if now.saturating_duration_since(last_callback_at) < IDLE_REPEAT_START_AFTER {
            return Ok(());
        }

        // Deliver the newest real frame first so repeats copy current content.
        self.drain_completed_readbacks()?;
        if self
            .readback
            .as_ref()
            .is_some_and(|readback| readback.pending_len() > 0)
        {
            return Ok(());
        }

        let (Some(anchor_instant), Some(last_submitted)) = (
            self.idle.anchor_instant,
            self.idle.last_submitted_source_timestamp_100ns,
        ) else {
            return Ok(());
        };
        let Some(last_frame) = self.idle.last_frame.as_ref() else {
            return Ok(());
        };
        let gpu_slot = last_frame.gpu_slot;

        let bgra = last_frame.bgra.as_ref().map(Arc::clone);
        let nv12 = last_frame.nv12.as_ref().map(Arc::clone);
        let (width, height, row_pitch) =
            (last_frame.width, last_frame.height, last_frame.row_pitch);

        let interval = 10_000_000_i64 / i64::from(self.options.frame_rate.max(1));
        let elapsed_100ns = (now.saturating_duration_since(anchor_instant).as_nanos() / 100)
            .min(i64::MAX as u128) as i64;
        let target = idle_repeat_target_timestamp_100ns(
            self.idle.anchor_source_timestamp_100ns,
            elapsed_100ns,
        );
        let Some((first_timestamp, count)) = repeat_schedule(last_submitted, target, interval)
        else {
            return Ok(());
        };

        if self.gpu_surface_requested {
            let Some(slot) = gpu_slot else {
                return Ok(());
            };
            if !self.idle.repeating {
                self.idle.repeating = true;
                tracing::info!(
                    width,
                    height,
                    fps = self.options.frame_rate,
                    "The screen is still; repeating the last image"
                );
            }
            for index in 0..count {
                let timestamp = first_timestamp.saturating_add(interval * index as i64);
                self.idle_repeat_frames_attempted += 1;
                // Every slot repeated so far shows the same picture.
                let slot = self
                    .idle
                    .last_frame
                    .as_ref()
                    .and_then(|frame| frame.gpu_slot)
                    .unwrap_or(slot);
                if let Err(error) =
                    self.submit_gpu_surface_frame(GpuFrameSource::Slot(slot), timestamp, interval)
                {
                    tracing::warn!(
                        %error,
                        "Could not repeat the last image"
                    );
                    self.fallback_to_software(&error)?;
                    return Ok(());
                }
                self.idle.repeated_in_streak += 1;
            }
            return Ok(());
        }

        let encoder_stats = self.encoder.stats();
        let repeat_count = idle_repeat_submission_count(
            count,
            encoder_stats.queue_depth as usize,
            self.encoder.input_queue_capacity(),
        );
        let (newly_deferred, deferred_high_watermark) = newly_deferred_repeat_count(
            count,
            repeat_count,
            first_timestamp,
            interval,
            self.idle.last_backpressure_deferred_timestamp_100ns,
        );
        self.idle_repeat_frames_deferred_backpressure += newly_deferred as u64;
        self.idle.last_backpressure_deferred_timestamp_100ns = deferred_high_watermark;
        if repeat_count == 0 {
            return Ok(());
        }
        if !self.idle.repeating {
            self.idle.repeating = true;
            tracing::info!(
                width,
                height,
                fps = self.options.frame_rate,
                "The screen is still; repeating the last image"
            );
        }
        for index in 0..repeat_count {
            self.idle_repeat_frames_attempted += 1;
            let repeated = ReadbackFrame {
                source_timestamp_100ns: first_timestamp.saturating_add(interval * index as i64),
                duration_100ns: interval,
                width,
                height,
                row_pitch,
                bgra: bgra.as_ref().map(Arc::clone),
                nv12: nv12.as_ref().map(Arc::clone),
            };
            self.submit_readback_frame(repeated)?;
            self.idle.repeated_in_streak += 1;
        }
        Ok(())
    }
}
