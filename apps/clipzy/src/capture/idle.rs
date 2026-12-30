//! What is needed to repeat the last image while the screen does not change.

use std::{sync::Arc, time::Instant};

use crate::nv12_buffer::PooledNv12Buffer;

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
