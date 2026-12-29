//! Decides which screen images become video frames and when.
//!
//! Windows can deliver images unevenly, in pairs, faster than the video or not at
//! all while the screen is still. Nothing here touches the GPU.

use std::{collections::VecDeque, time::Instant};

pub(super) fn idle_repeat_submission_count(
    requested: usize,
    queue_depth: usize,
    queue_capacity: usize,
) -> usize {
    requested.min(queue_capacity.saturating_sub(queue_depth))
}

/// Counts newly deferred repeat timestamps without recounting the same
/// pending source-clock slots on every supervisor wake-up while the encoder
/// queue remains full. Returns the updated high-water timestamp.
pub(super) fn newly_deferred_repeat_count(
    total_count: usize,
    accepted_count: usize,
    first_timestamp_100ns: i64,
    interval_100ns: i64,
    last_reported_timestamp_100ns: Option<i64>,
) -> (usize, Option<i64>) {
    if accepted_count >= total_count || interval_100ns <= 0 {
        return (0, last_reported_timestamp_100ns);
    }

    let first_deferred_index = accepted_count as i128;
    let first_new_index = last_reported_timestamp_100ns.map_or(first_deferred_index, |last| {
        let last_reported_index = (i128::from(last) - i128::from(first_timestamp_100ns))
            .div_euclid(i128::from(interval_100ns));
        first_deferred_index.max(last_reported_index.saturating_add(1))
    });
    let total_count_i128 = total_count as i128;
    let newly_deferred = total_count_i128
        .saturating_sub(first_new_index)
        .clamp(0, total_count_i128) as usize;
    let last_deferred_timestamp = i128::from(first_timestamp_100ns)
        .saturating_add(
            i128::from(interval_100ns).saturating_mul(total_count.saturating_sub(1) as i128),
        )
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let high_watermark = Some(
        last_reported_timestamp_100ns.map_or(last_deferred_timestamp, |last| {
            last.max(last_deferred_timestamp)
        }),
    );

    (newly_deferred, high_watermark)
}

/// Repeated timestamps stay this far behind the wall-clock projection of the
/// WGC source clock. WGC frame callbacks can be delivered after the source
/// timestamp, especially when FrameArrived events are coalesced. A 250 ms guard
/// keeps the repeat timeline from overtaking a resumed real frame by a few
/// queued frames; the replay buffer already retains finalization headroom.
pub(super) const IDLE_REPEAT_SAFETY_LAG_100NS: i64 = 2_500_000;
/// Upper bound of repeated frames queued per supervisor wake-up.
pub(super) const IDLE_REPEAT_MAX_BURST: usize = 6;
/// After a stall longer than this (for example the PC slept) the timeline skips
/// ahead instead of replaying every missed frame.
pub(super) const IDLE_REPEAT_MAX_CATCHUP_100NS: i64 = 20_000_000;
// WGC timestamps can jitter by a fraction of a millisecond around the nominal
// refresh interval. A strict integer 100 ns deadline can otherwise reject every
// other frame on a display running just under the configured target rate.
pub(super) const FRAME_PACER_EARLY_TOLERANCE_100NS: i64 = 10_000; // 1 ms
/// Unused output slots the pacer may still fill later. A game running below or
/// near the target delivers frames unevenly: one slot stays empty and the next
/// receives two frames. Without this credit the second one was discarded.
pub(super) const FRAME_PACER_CREDIT_INTERVALS: i64 = 2;
/// Recovered frames keep at least this fraction of the output period between
/// them, so a very fast source cannot fill the credit with near-duplicates.
pub(super) const FRAME_PACER_MIN_SPACING_DIVISOR: i64 = 3;
/// Source intervals averaged to estimate the real rhythm of a source whose
/// frames Windows delivers in groups. Even, so pairs do not bias the average.
pub(super) const SOURCE_SMOOTHING_INTERVALS: usize = 8;
/// Frames that keep being spread after the last repeated timestamp.
pub(super) const SOURCE_SMOOTHING_HOLD_FRAMES: u32 = 16;
/// Each frame corrects 1/10 of its distance to the Windows timestamp: enough to
/// follow the source clock without copying the uneven delivery.
pub(super) const SOURCE_SMOOTHING_CORRECTION_DIVISOR: i64 = 10;
/// Largest distance between a spread frame and its Windows timestamp, so video
/// and audio stay together.
pub(super) const SOURCE_SMOOTHING_MAX_SHIFT_100NS: i64 = 200_000; // 20 ms
/// A longer gap is a real pause: the rhythm before it says nothing about after.
pub(super) const SOURCE_SMOOTHING_RESET_GAP_100NS: i64 = 1_500_000; // 150 ms
/// Frames too close together are spread only if the source needs at least this
/// share of the output period per frame. A faster one has frames to spare.
pub(super) const SOURCE_SMOOTHING_SLOW_SOURCE_PERCENT: i64 = 90;
/// A repeated timestamp whose changes cover less than 1/50 of the screen is the
/// same image with the mouse pointer redrawn, not a new game frame.
pub(super) const SOURCE_SAME_IMAGE_AREA_DIVISOR: u64 = 50;
/// Keep a short cadence window so old idle/stall intervals do not distort the
/// current WGC delivery rate reported by diagnostic heartbeats.
pub(super) const CADENCE_RECENT_INTERVAL_CAPACITY: usize = 300;

/// Measures source-frame timestamp spacing independently of callback CPU time.
/// WGC timestamps describe when the captured frame was produced; callback arrival
/// can be delayed by readback work and is therefore a different signal.
#[derive(Default)]
pub(super) struct SourceCadenceStats {
    previous_timestamp_100ns: Option<i64>,
    interval_count: u64,
    total_interval_100ns: u128,
    previous_callback_started: Option<Instant>,
    callback_interval_count: u64,
    total_callback_interval_ns: u128,
    maximum_callback_interval_ns: u64,
    recent_callback_intervals_ns: VecDeque<u64>,
    recent_source_intervals_100ns: VecDeque<u64>,
    recent_pacer_decisions: VecDeque<(i64, bool)>,
    maximum_interval_100ns: u64,
    pub(super) intervals_over_1_5x_target: u64,
    pub(super) intervals_over_2x_target: u64,
    non_monotonic_timestamps: u64,
    /// Longest gaps since the previous heartbeat. Comparing them tells whether a
    /// pause came from the screen itself or from frames clipzy lost afterwards.
    heartbeat_maximum_source_interval_100ns: u64,
    /// Interval of the newest source frame. It joins the heartbeat maximum when
    /// the next frame arrives, because a heartbeat is written between receiving
    /// a frame and submitting it; both gaps then belong to the same window.
    newest_source_interval_100ns: u64,
    heartbeat_maximum_submitted_interval_100ns: u64,
    previous_submitted_timestamp_100ns: Option<i64>,
}

impl SourceCadenceStats {
    pub(super) fn record_callback_start(&mut self, callback_started: Instant) {
        if let Some(previous) = self.previous_callback_started {
            let interval_ns = callback_started
                .saturating_duration_since(previous)
                .as_nanos()
                .min(u128::from(u64::MAX)) as u64;
            self.callback_interval_count += 1;
            self.total_callback_interval_ns += u128::from(interval_ns);
            self.maximum_callback_interval_ns = self.maximum_callback_interval_ns.max(interval_ns);
            Self::push_recent_interval(&mut self.recent_callback_intervals_ns, interval_ns);
        }
        self.previous_callback_started = Some(callback_started);
    }

    fn push_recent_interval(intervals: &mut VecDeque<u64>, interval: u64) {
        intervals.push_back(interval);
        if intervals.len() > CADENCE_RECENT_INTERVAL_CAPACITY {
            intervals.pop_front();
        }
    }

    fn recent_fps(intervals: &VecDeque<u64>, units_per_second: f64) -> f64 {
        let total: u128 = intervals.iter().map(|value| u128::from(*value)).sum();
        if intervals.is_empty() || total == 0 {
            0.0
        } else {
            intervals.len() as f64 * units_per_second / total as f64
        }
    }

    fn recent_maximum_ms(intervals: &VecDeque<u64>, units_per_ms: f64) -> f64 {
        intervals.iter().copied().max().unwrap_or(0) as f64 / units_per_ms
    }

    pub(super) fn recent_source_fps(&self) -> f64 {
        Self::recent_fps(&self.recent_source_intervals_100ns, 10_000_000.0)
    }

    pub(super) fn recent_callback_fps(&self) -> f64 {
        Self::recent_fps(&self.recent_callback_intervals_ns, 1_000_000_000.0)
    }

    pub(super) fn recent_source_maximum_interval_ms(&self) -> f64 {
        Self::recent_maximum_ms(&self.recent_source_intervals_100ns, 10_000.0)
    }

    pub(super) fn recent_callback_maximum_interval_ms(&self) -> f64 {
        Self::recent_maximum_ms(&self.recent_callback_intervals_ns, 1_000_000.0)
    }

    pub(super) fn record_pacer_decision(&mut self, timestamp_100ns: i64, accepted: bool) {
        self.recent_pacer_decisions
            .push_back((timestamp_100ns, accepted));
        if self.recent_pacer_decisions.len() > CADENCE_RECENT_INTERVAL_CAPACITY {
            self.recent_pacer_decisions.pop_front();
        }
    }

    pub(super) fn recent_pacer_decision_counts(&self) -> (u64, u64) {
        self.recent_pacer_decisions.iter().fold(
            (0_u64, 0_u64),
            |(accepted, dropped), (_, decision)| {
                if *decision {
                    (accepted.saturating_add(1), dropped)
                } else {
                    (accepted, dropped.saturating_add(1))
                }
            },
        )
    }

    pub(super) fn recent_pacer_accepted_fps(&self) -> f64 {
        let (Some((first_timestamp, _)), Some((last_timestamp, _))) = (
            self.recent_pacer_decisions.front(),
            self.recent_pacer_decisions.back(),
        ) else {
            return 0.0;
        };
        let elapsed = last_timestamp.saturating_sub(*first_timestamp);
        if elapsed <= 0 {
            return 0.0;
        }
        let (accepted, _) = self.recent_pacer_decision_counts();
        accepted as f64 * 10_000_000.0 / elapsed as f64
    }

    pub(super) fn callback_fps(&self) -> f64 {
        if self.callback_interval_count == 0 || self.total_callback_interval_ns == 0 {
            0.0
        } else {
            self.callback_interval_count as f64 * 1_000_000_000.0
                / self.total_callback_interval_ns as f64
        }
    }

    pub(super) fn average_callback_interval_ms(&self) -> f64 {
        if self.callback_interval_count == 0 {
            0.0
        } else {
            self.total_callback_interval_ns as f64
                / self.callback_interval_count as f64
                / 1_000_000.0
        }
    }

    pub(super) fn maximum_callback_interval_ms(&self) -> f64 {
        self.maximum_callback_interval_ns as f64 / 1_000_000.0
    }

    pub(super) fn record(&mut self, timestamp_100ns: i64, target_fps: u32) {
        let Some(previous) = self.previous_timestamp_100ns else {
            self.previous_timestamp_100ns = Some(timestamp_100ns);
            return;
        };

        match timestamp_100ns.checked_sub(previous) {
            Some(interval) if interval > 0 => {
                let interval = interval as u64;
                let target_interval = 10_000_000_u64 / u64::from(target_fps.max(1));
                self.interval_count += 1;
                self.total_interval_100ns += u128::from(interval);
                Self::push_recent_interval(&mut self.recent_source_intervals_100ns, interval);
                self.maximum_interval_100ns = self.maximum_interval_100ns.max(interval);
                self.heartbeat_maximum_source_interval_100ns = self
                    .heartbeat_maximum_source_interval_100ns
                    .max(self.newest_source_interval_100ns);
                self.newest_source_interval_100ns = interval;
                if u128::from(interval) * 2 > u128::from(target_interval) * 3 {
                    self.intervals_over_1_5x_target += 1;
                }
                if interval > target_interval.saturating_mul(2) {
                    self.intervals_over_2x_target += 1;
                }
                // Advance only after a valid positive interval. A repeated or
                // regressing timestamp must not create a false gap on the
                // following frame.
                self.previous_timestamp_100ns = Some(timestamp_100ns);
            }
            _ => {
                self.non_monotonic_timestamps += 1;
            }
        }
    }

    /// Records a frame the encoder accepted, real or repeated.
    pub(super) fn record_submitted(&mut self, timestamp_100ns: i64) {
        if let Some(previous) = self.previous_submitted_timestamp_100ns {
            let interval = timestamp_100ns.saturating_sub(previous).max(0) as u64;
            self.heartbeat_maximum_submitted_interval_100ns = self
                .heartbeat_maximum_submitted_interval_100ns
                .max(interval);
        }
        self.previous_submitted_timestamp_100ns = Some(timestamp_100ns);
    }

    /// Records the gap left by a waiting frame that a newer one replaced.
    pub(super) fn record_replaced_gap(&mut self, gap_100ns: i64) {
        self.heartbeat_maximum_submitted_interval_100ns = self
            .heartbeat_maximum_submitted_interval_100ns
            .max(gap_100ns.max(0) as u64);
    }

    /// Returns the longest (source, submitted) gaps in milliseconds since the
    /// previous call and starts a new window.
    pub(super) fn take_heartbeat_maximum_intervals_ms(&mut self) -> (f64, f64) {
        let source = std::mem::take(&mut self.heartbeat_maximum_source_interval_100ns);
        let submitted = std::mem::take(&mut self.heartbeat_maximum_submitted_interval_100ns);
        (source as f64 / 10_000.0, submitted as f64 / 10_000.0)
    }

    pub(super) fn observed_fps(&self) -> f64 {
        if self.interval_count == 0 || self.total_interval_100ns == 0 {
            0.0
        } else {
            self.interval_count as f64 * 10_000_000.0 / self.total_interval_100ns as f64
        }
    }

    pub(super) fn average_interval_ms(&self) -> f64 {
        if self.interval_count == 0 {
            0.0
        } else {
            self.total_interval_100ns as f64 / self.interval_count as f64 / 10_000.0
        }
    }

    pub(super) fn maximum_interval_ms(&self) -> f64 {
        self.maximum_interval_100ns as f64 / 10_000.0
    }
}

/// Projects the current source-clock position while retaining the configured
/// guard behind wall clock so a late WGC callback can still be accepted.
pub(super) fn idle_repeat_target_timestamp_100ns(
    anchor_source_timestamp_100ns: i64,
    elapsed_100ns: i64,
) -> i64 {
    anchor_source_timestamp_100ns
        .saturating_add(elapsed_100ns)
        .saturating_sub(IDLE_REPEAT_SAFETY_LAG_100NS)
}

/// Plans the repeated frames for one wake-up: the first timestamp and how many
/// frames, spaced `interval_100ns` apart, fit between the last submitted frame
/// and `target_100ns`. `None` means the next frame slot is not due yet.
pub(super) fn repeat_schedule(
    last_submitted_100ns: i64,
    target_100ns: i64,
    interval_100ns: i64,
) -> Option<(i64, usize)> {
    let interval = interval_100ns.max(1);
    let mut first = last_submitted_100ns.saturating_add(interval);
    if first > target_100ns {
        return None;
    }
    if target_100ns.saturating_sub(first) > IDLE_REPEAT_MAX_CATCHUP_100NS {
        first = target_100ns.saturating_sub(interval);
    }
    let available = (target_100ns - first) / interval + 1;
    let count = available.min(IDLE_REPEAT_MAX_BURST as i64).max(1) as usize;
    Some((first, count))
}

/// Selects frames on the capture timestamp timeline instead of relying on
/// WGC's OS-side minimum update interval to produce the configured FPS.
///
/// This is important on high-refresh displays: for example, 144 Hz cannot be
/// downsampled to 60 FPS by requiring every accepted frame to be at least
/// 16.67 ms after the previous one (that would produce only 48 FPS). Advancing
/// a fixed deadline preserves the 60 FPS average with alternating 2/3-refresh
/// source-frame spacing, without duplicating frames or changing timestamps.
///
/// The deadline may lag behind the source by `FRAME_PACER_CREDIT_INTERVALS`, so
/// frames of an uneven source below the target rate are kept. The long-term
/// average still cannot exceed the target rate.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CaptureFramePacer {
    next_deadline_100ns: Option<i64>,
    last_source_timestamp_100ns: Option<i64>,
    last_accepted_timestamp_100ns: Option<i64>,
}

impl CaptureFramePacer {
    pub(super) fn should_accept(&mut self, timestamp_100ns: i64, target_fps: u32) -> bool {
        if self
            .last_source_timestamp_100ns
            .is_some_and(|previous| timestamp_100ns <= previous)
        {
            return false;
        }
        self.last_source_timestamp_100ns = Some(timestamp_100ns);

        let interval_100ns = (10_000_000_i64 / i64::from(target_fps.max(1))).max(1);
        let Some(next_deadline) = self.next_deadline_100ns else {
            self.next_deadline_100ns = Some(timestamp_100ns.saturating_add(interval_100ns));
            self.last_accepted_timestamp_100ns = Some(timestamp_100ns);
            return true;
        };

        // Accept a source frame up to 1 ms before the ideal deadline. WGC's
        // timestamps are quantized/jittered; strict comparison against the
        // truncated 100 ns frame period can turn a nominal 59.94/60 Hz source
        // into ~30 FPS by rejecting alternating frames. This tolerance is far
        // smaller than the 16.67 ms output period and does not synthesize frames.
        if timestamp_100ns.saturating_add(FRAME_PACER_EARLY_TOLERANCE_100NS) < next_deadline {
            return false;
        }

        if self.last_accepted_timestamp_100ns.is_some_and(|previous| {
            timestamp_100ns.saturating_sub(previous)
                < interval_100ns / FRAME_PACER_MIN_SPACING_DIVISOR
        }) {
            return false;
        }

        // Consume exactly one output slot. Slots older than the credit are
        // forgotten, so a long stall is not followed by a burst of frames.
        let oldest_deadline = timestamp_100ns
            .saturating_add(interval_100ns)
            .saturating_sub(interval_100ns.saturating_mul(FRAME_PACER_CREDIT_INTERVALS));
        self.next_deadline_100ns = Some(
            next_deadline
                .saturating_add(interval_100ns)
                .max(oldest_deadline),
        );
        self.last_accepted_timestamp_100ns = Some(timestamp_100ns);
        true
    }
}

/// Gives every captured frame its own moment on the replay timeline.
///
/// When a game saturates the GPU, Windows delivers its frames in groups: two
/// different images with the same timestamp, or one screen refresh apart,
/// followed by a long gap. Discarding every repeated timestamp lost about a
/// third of the frames and left the rest unevenly spaced. While repeats with a
/// new image keep appearing, this spreads the frames at the recent average
/// rhythm. Any other source keeps the exact Windows timestamps.
///
/// Desktop Duplication reports the same groups with timestamps 1 to 3 ms apart,
/// too close for the pacer to keep both. In a source no faster than the output
/// they are spread in the same way.
///
/// Windows also repeats a timestamp only to redraw the mouse pointer; the
/// caller reports those as `same_image` and they are discarded.
#[derive(Debug, Default)]
pub(super) struct SourceTimestampSmoother {
    recent_100ns: VecDeque<i64>,
    last_output_100ns: Option<i64>,
    smoothing_frames_left: u32,
    pub(super) repeated_timestamps: u64,
    pub(super) same_image_repeats: u64,
    pub(super) retimed_frames: u64,
}

/// Whether the regions Windows reports as changed are too small to be a new
/// game image. An empty report says nothing, so the frame counts as new.
pub(super) fn is_same_image(
    changed_areas: impl IntoIterator<Item = u64>,
    width: u32,
    height: u32,
) -> bool {
    let changed = changed_areas.into_iter().sum::<u64>();
    let screen = u64::from(width) * u64::from(height);
    changed > 0 && changed < screen / SOURCE_SAME_IMAGE_AREA_DIVISOR
}

impl SourceTimestampSmoother {
    pub(super) fn repeats_previous(&self, timestamp_100ns: i64) -> bool {
        self.recent_100ns.back() == Some(&timestamp_100ns)
    }

    /// Returns the timeline position of a frame, strictly increasing between
    /// calls. `None` means the frame has no valid position and is discarded:
    /// its timestamp went backwards, repeated too many times in a row or
    /// repeated without a new image.
    pub(super) fn place(
        &mut self,
        timestamp_100ns: i64,
        target_fps: u32,
        same_image: bool,
    ) -> Option<i64> {
        let (Some(&previous), Some(last_output)) =
            (self.recent_100ns.back(), self.last_output_100ns)
        else {
            self.recent_100ns.push_back(timestamp_100ns);
            self.last_output_100ns = Some(timestamp_100ns);
            return Some(timestamp_100ns);
        };
        let interval = timestamp_100ns.saturating_sub(previous);
        if interval < 0 {
            return None;
        }
        if interval == 0 && same_image {
            self.same_image_repeats += 1;
            return None;
        }

        if interval > SOURCE_SMOOTHING_RESET_GAP_100NS {
            self.recent_100ns.clear();
        }
        self.recent_100ns.push_back(timestamp_100ns);
        while self.recent_100ns.len() > SOURCE_SMOOTHING_INTERVALS + 1 {
            self.recent_100ns.pop_front();
        }

        let oldest = self
            .recent_100ns
            .front()
            .copied()
            .unwrap_or(timestamp_100ns);
        let intervals = self.recent_100ns.len().saturating_sub(1).max(1) as i64;
        let rhythm = timestamp_100ns.saturating_sub(oldest) / intervals;
        let output_interval = 10_000_000_i64 / i64::from(target_fps.max(1));
        // The pacer discards frames closer than this.
        let pacer_spacing = output_interval / FRAME_PACER_MIN_SPACING_DIVISOR;
        let grouped = interval == 0
            || (interval < pacer_spacing
                && rhythm >= output_interval / 100 * SOURCE_SMOOTHING_SLOW_SOURCE_PERCENT);
        if grouped {
            self.repeated_timestamps += 1;
            self.smoothing_frames_left = SOURCE_SMOOTHING_HOLD_FRAMES;
        } else if self.recent_100ns.len() == 1 {
            self.smoothing_frames_left = 0;
        } else {
            self.smoothing_frames_left = self.smoothing_frames_left.saturating_sub(1);
        }
        // A source faster than the pacer keeps its own rhythm, so the timeline
        // never runs ahead of it.
        let minimum_spacing = pacer_spacing.min(rhythm).max(1);
        let earliest = last_output.saturating_add(minimum_spacing);
        let output = if self.smoothing_frames_left == 0 {
            if timestamp_100ns > last_output {
                timestamp_100ns
            } else {
                earliest
            }
        } else {
            let expected = last_output.saturating_add(rhythm);
            let correction =
                timestamp_100ns.saturating_sub(expected) / SOURCE_SMOOTHING_CORRECTION_DIVISOR;
            expected
                .saturating_add(correction)
                .clamp(
                    timestamp_100ns.saturating_sub(SOURCE_SMOOTHING_MAX_SHIFT_100NS),
                    timestamp_100ns.saturating_add(SOURCE_SMOOTHING_MAX_SHIFT_100NS),
                )
                .max(earliest)
        };
        // Only a long run of identical timestamps gets here.
        if output > timestamp_100ns.saturating_add(2 * SOURCE_SMOOTHING_MAX_SHIFT_100NS) {
            return None;
        }
        if output != timestamp_100ns {
            self.retimed_frames += 1;
        }
        self.last_output_100ns = Some(output);
        Some(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn idle_repeat_submission_respects_encoder_queue_headroom() {
        assert_eq!(idle_repeat_submission_count(6, 0, 6), 6);
        assert_eq!(idle_repeat_submission_count(6, 3, 6), 3);
        assert_eq!(idle_repeat_submission_count(6, 5, 6), 1);
        assert_eq!(idle_repeat_submission_count(6, 6, 6), 0);
        assert_eq!(idle_repeat_submission_count(6, 8, 6), 0);
        assert_eq!(idle_repeat_submission_count(2, 1, 6), 2);
    }

    #[test]
    fn idle_repeat_backpressure_deferral_counter_does_not_recount_same_timestamps() {
        let (first_count, high_watermark) = newly_deferred_repeat_count(6, 3, 1_000, 100, None);
        assert_eq!(first_count, 3);
        assert_eq!(high_watermark, Some(1_500));

        let (same_schedule_count, same_high_watermark) =
            newly_deferred_repeat_count(6, 0, 1_000, 100, high_watermark);
        assert_eq!(same_schedule_count, 0);
        assert_eq!(same_high_watermark, high_watermark);

        let (one_new_count, next_high_watermark) =
            newly_deferred_repeat_count(7, 0, 1_000, 100, high_watermark);
        assert_eq!(one_new_count, 1);
        assert_eq!(next_high_watermark, Some(1_600));

        let (caught_up_count, preserved_high_watermark) =
            newly_deferred_repeat_count(6, 6, 1_000, 100, high_watermark);
        assert_eq!(caught_up_count, 0);
        assert_eq!(preserved_high_watermark, high_watermark);
    }

    #[test]
    fn heartbeat_gaps_separate_source_pauses_from_lost_frames() {
        let mut cadence = SourceCadenceStats::default();
        for timestamp in [0, 200_000, 400_000, 600_000] {
            cadence.record(timestamp, 60);
        }
        // The frames at 200_000 and 400_000 never reached the encoder.
        cadence.record_submitted(0);
        cadence.record_submitted(600_000);
        assert_eq!(cadence.take_heartbeat_maximum_intervals_ms(), (20.0, 60.0));
        assert_eq!(cadence.take_heartbeat_maximum_intervals_ms(), (0.0, 0.0));
    }

    #[test]
    fn heartbeat_source_gap_joins_the_window_of_its_submission() {
        let mut cadence = SourceCadenceStats::default();
        cadence.record(0, 60);
        cadence.record_submitted(0);
        // The heartbeat runs after receiving this late frame, before sending it.
        cadence.record(1_000_000, 60);
        assert_eq!(cadence.take_heartbeat_maximum_intervals_ms(), (0.0, 0.0));
        cadence.record_submitted(1_000_000);
        cadence.record(1_166_667, 60);
        assert_eq!(
            cadence.take_heartbeat_maximum_intervals_ms(),
            (100.0, 100.0)
        );
    }

    /// Runs WGC timestamps through the smoother and the pacer, like a session.
    fn placed_and_accepted(timestamps: &[i64], fps: u32) -> Vec<(i64, i64)> {
        let mut smoother = SourceTimestampSmoother::default();
        let mut pacer = CaptureFramePacer::default();
        timestamps
            .iter()
            .filter_map(|&source| {
                let placed = smoother.place(source, fps, false)?;
                pacer.should_accept(placed, fps).then_some((source, placed))
            })
            .collect()
    }

    fn assert_strictly_increasing(frames: &[(i64, i64)]) {
        assert!(frames.windows(2).all(|pair| pair[1].1 > pair[0].1));
    }

    #[test]
    fn smoother_leaves_sources_without_repeated_timestamps_untouched() {
        const REFRESH: i64 = 69_444; // 144 Hz
        let steady_60 = (0..600).map(|n| n * 166_667).collect::<Vec<_>>();
        let steady_144 = (0..1_440).map(|n| n * REFRESH).collect::<Vec<_>>();
        let uneven_40 = (0..400)
            .map(|n| (n * 250_000 / REFRESH) * REFRESH)
            .collect::<Vec<_>>();
        let with_pauses = (0..600)
            .map(|n| n * 166_667 + (n / 60) * 5_000_000)
            .collect::<Vec<_>>();
        for source in [steady_60, steady_144, uneven_40, with_pauses] {
            let mut smoother = SourceTimestampSmoother::default();
            for timestamp in source {
                assert_eq!(smoother.place(timestamp, 60, false), Some(timestamp));
            }
            assert_eq!(smoother.retimed_frames, 0);
            assert_eq!(smoother.repeated_timestamps, 0);
        }
    }

    #[test]
    fn smoother_keeps_and_spreads_frames_delivered_in_pairs() {
        // Pattern of a real heavy game at ~40 FPS on a 144 Hz screen: every
        // 48.6 ms two images arrive together, and in one pair out of three the
        // second is stamped one refresh later.
        const REFRESH: i64 = 69_444;
        let mut source = Vec::new();
        for pair in 0..300_i64 {
            let first = 1_000_000_000 + pair * 7 * REFRESH;
            source.push(first);
            source.push(if pair % 3 == 0 {
                first + REFRESH
            } else {
                first
            });
        }

        // Without spreading, the pacer alone loses every repeated timestamp. The
        // second frame of a session is early in both cases: no slot is free yet.
        let mut pacer = CaptureFramePacer::default();
        let accepted_before = source
            .iter()
            .filter(|&&timestamp| pacer.should_accept(timestamp, 60))
            .count();
        assert_eq!(accepted_before, 399);

        let frames = placed_and_accepted(&source, 60);
        assert_eq!(frames.len(), source.len() - 1);
        assert_strictly_increasing(&frames);
        // After settling, spacing stays near 24.3 ms instead of 7 and 42 ms.
        let settled = &frames[40..];
        for pair in settled.windows(2) {
            let spacing = pair[1].1 - pair[0].1;
            assert!((180_000..=310_000).contains(&spacing), "{spacing}");
        }
        // On average the video stays on the Windows clock, together with audio.
        let average_shift = settled
            .iter()
            .map(|(source, placed)| placed - source)
            .sum::<i64>()
            / settled.len() as i64;
        assert!(average_shift.abs() < 50_000, "{average_shift}");
    }

    #[test]
    fn smoother_spreads_pairs_that_are_a_few_milliseconds_apart() {
        // Measured with Desktop Duplication on a real heavy game at ~41 FPS:
        // two images 1.5 to 3 ms apart, then nothing for about 50 ms.
        let mut source = Vec::new();
        let mut now = 1_000_000_000_i64;
        for pair in 0..300_i64 {
            source.push(now);
            source.push(now + [15_000, 19_000, 30_000][pair as usize % 3]);
            now += [505_000, 470_000, 520_000][pair as usize % 3];
        }
        let mut pacer = CaptureFramePacer::default();
        let accepted_before = source
            .iter()
            .filter(|&&timestamp| pacer.should_accept(timestamp, 60))
            .count();
        assert_eq!(accepted_before, 300);

        let frames = placed_and_accepted(&source, 60);
        assert!(frames.len() >= source.len() - 2, "{}", frames.len());
        assert_strictly_increasing(&frames);
        for pair in frames[40..].windows(2) {
            let spacing = pair[1].1 - pair[0].1;
            assert!((170_000..=330_000).contains(&spacing), "{spacing}");
        }

        // A fast source has frames to spare, however uneven it is.
        for fps in [90, 144, 240] {
            let mut smoother = SourceTimestampSmoother::default();
            for frame in 0..1_000_i64 {
                let even = frame * 10_000_000 / fps;
                let timestamp = even + if frame % 2 == 0 { 0 } else { -20_000 };
                assert_eq!(smoother.place(timestamp, 60, false), Some(timestamp));
            }
        }
    }

    #[test]
    fn smoother_returns_to_exact_timestamps_after_repeats_and_pauses() {
        let mut smoother = SourceTimestampSmoother::default();
        for pair in 0..20_i64 {
            smoother.place(pair * 500_000, 60, false);
            smoother.place(pair * 500_000, 60, false);
        }
        assert!(smoother.retimed_frames > 0);
        // A pause ends the smoothing at once.
        let after_pause = 19 * 500_000 + 3_000_000;
        assert_eq!(smoother.place(after_pause, 60, false), Some(after_pause));
        assert_eq!(
            smoother.place(after_pause + 166_667, 60, false),
            Some(after_pause + 166_667)
        );

        // Without a pause it ends once repeats stop appearing.
        smoother.place(after_pause + 166_667, 60, false);
        let mut timestamp = after_pause + 166_667;
        let mut last = None;
        for _ in 0..40 {
            timestamp += 166_667;
            last = smoother.place(timestamp, 60, false);
        }
        assert_eq!(last, Some(timestamp));
    }

    #[test]
    fn smoother_never_drifts_reorders_or_exceeds_the_target_rate() {
        // Pseudo-random deliveries: repeats, single refreshes, long gaps and
        // screens from 60 to 240 Hz, at both output rates.
        for (seed, refresh) in [(1_u64, 166_667_i64), (2, 69_444), (3, 41_667), (4, 69_444)] {
            for fps in [30_u32, 60] {
                let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut random = move |limit: u64| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state % limit
                };
                let mut timestamp = 1_000_000_000_i64;
                let source = (0..20_000)
                    .map(|_| {
                        timestamp += match random(20) {
                            0..=6 => 0,
                            7..=14 => refresh,
                            15..=18 => refresh * (2 + random(4) as i64),
                            _ => refresh * (5 + random(60) as i64),
                        };
                        timestamp
                    })
                    .collect::<Vec<_>>();
                let frames = placed_and_accepted(&source, fps);
                assert_strictly_increasing(&frames);
                for (source, placed) in &frames {
                    assert!((placed - source).abs() <= 400_000);
                }
                let seconds = (frames[frames.len() - 1].1 - frames[0].1) as f64 / 10_000_000.0;
                assert!(frames.len() as f64 / seconds <= f64::from(fps) + 0.5);
            }
        }
    }

    #[test]
    fn smoother_ignores_repeats_that_only_redraw_the_mouse_pointer() {
        let mut smoother = SourceTimestampSmoother::default();
        for frame in 0..200_i64 {
            let timestamp = frame * 250_000;
            assert_eq!(smoother.place(timestamp, 60, false), Some(timestamp));
            assert!(smoother.repeats_previous(timestamp));
            assert_eq!(smoother.place(timestamp, 60, true), None);
        }
        assert_eq!(smoother.same_image_repeats, 200);
        assert_eq!(smoother.repeated_timestamps, 0);
        assert_eq!(smoother.retimed_frames, 0);
        // A small change at a new moment is still recorded: on the desktop the
        // pointer may be the only thing moving.
        assert_eq!(smoother.place(50_000_000, 60, true), Some(50_000_000));
    }

    #[test]
    fn only_a_small_reported_change_counts_as_the_same_image() {
        use super::is_same_image;
        assert!(is_same_image([704], 1920, 1080)); // mouse pointer
        assert!(is_same_image([704, 16_384], 1920, 1080));
        assert!(!is_same_image([1920 * 1080], 1920, 1080));
        assert!(!is_same_image([640 * 360], 1920, 1080));
        assert!(!is_same_image([], 1920, 1080));
        assert!(!is_same_image([0], 1920, 1080));
    }

    #[test]
    fn smoother_discards_backward_and_endlessly_repeated_timestamps() {
        let mut smoother = SourceTimestampSmoother::default();
        assert_eq!(smoother.place(1_000_000, 60, false), Some(1_000_000));
        assert_eq!(smoother.place(900_000, 60, false), None);
        assert_eq!(smoother.place(1_166_667, 60, false), Some(1_166_667));

        let placed = (0..500)
            .filter_map(|_| smoother.place(1_166_667, 60, false))
            .collect::<Vec<_>>();
        assert!(placed.windows(2).all(|pair| pair[1] > pair[0]));
        assert!(placed.iter().all(|value| *value <= 1_166_667 + 400_000));
        // The source continues normally afterwards.
        assert_eq!(smoother.place(4_000_000, 60, false), Some(4_000_000));
    }

    #[test]
    fn source_cadence_measures_sixty_fps_from_qpc_timestamps() {
        let mut cadence = SourceCadenceStats::default();
        for timestamp in [0, 166_667, 333_334, 500_001, 666_668] {
            cadence.record(timestamp, 60);
        }

        assert!((cadence.observed_fps() - 60.0).abs() < 0.01);
        assert!((cadence.average_interval_ms() - 16.6667).abs() < 0.01);
        assert_eq!(cadence.intervals_over_1_5x_target, 0);
        assert_eq!(cadence.non_monotonic_timestamps, 0);
    }

    #[test]
    fn source_cadence_counts_long_gaps_and_ignores_non_monotonic_intervals() {
        let mut cadence = SourceCadenceStats::default();
        for timestamp in [0, 166_667, 500_001, 400_000, 666_668] {
            cadence.record(timestamp, 60);
        }

        assert_eq!(cadence.intervals_over_1_5x_target, 1);
        assert_eq!(cadence.intervals_over_2x_target, 1);
        assert_eq!(cadence.non_monotonic_timestamps, 1);
        assert!((cadence.maximum_interval_ms() - 33.3334).abs() < 0.01);
    }

    #[test]
    fn repeated_source_timestamp_does_not_create_a_false_gap_afterward() {
        let mut cadence = SourceCadenceStats::default();
        for timestamp in [0, 166_667, 166_667, 333_334] {
            cadence.record(timestamp, 60);
        }

        assert_eq!(cadence.non_monotonic_timestamps, 1);
        assert_eq!(cadence.interval_count, 2);
        assert!((cadence.observed_fps() - 60.0).abs() < 0.01);
        assert!((cadence.maximum_interval_ms() - 16.6667).abs() < 0.01);
    }

    #[test]
    fn callback_arrival_cadence_is_measured_separately_from_source_timestamps() {
        let mut cadence = SourceCadenceStats::default();
        let start = Instant::now();
        cadence.record_callback_start(start);
        cadence.record_callback_start(start + Duration::from_millis(20));
        cadence.record_callback_start(start + Duration::from_millis(40));

        assert!((cadence.callback_fps() - 50.0).abs() < 0.01);
        assert!((cadence.average_callback_interval_ms() - 20.0).abs() < 0.01);
        assert!((cadence.maximum_callback_interval_ms() - 20.0).abs() < 0.01);
    }

    #[test]
    fn recent_cadence_excludes_old_idle_gaps_but_lifetime_max_preserves_them() {
        let mut cadence = SourceCadenceStats::default();
        cadence.record(0, 60);
        cadence.record(14_229_225, 60); // 1.4229 s idle/stall interval.
        for index in 1..=CADENCE_RECENT_INTERVAL_CAPACITY {
            cadence.record(14_229_225 + index as i64 * 83_333, 60);
        }

        assert!(cadence.observed_fps() < 120.0);
        assert!((cadence.recent_source_fps() - 120.0).abs() < 0.1);
        assert!(cadence.maximum_interval_ms() > 1_400.0);
        assert!((cadence.recent_source_maximum_interval_ms() - 8.3333).abs() < 0.01);
    }

    #[test]
    fn recent_pacer_window_reports_local_acceptance_and_is_bounded() {
        let mut cadence = SourceCadenceStats::default();
        for frame in 0_i64..400 {
            let accepted = frame % 2 == 0;
            cadence.record_pacer_decision(frame * 100_000, accepted);
        }

        let (accepted, dropped) = cadence.recent_pacer_decision_counts();
        assert_eq!(accepted + dropped, CADENCE_RECENT_INTERVAL_CAPACITY as u64);
        assert_eq!(accepted, 150);
        assert_eq!(dropped, 150);
        assert!(cadence.recent_pacer_accepted_fps() > 0.0);
    }

    #[test]
    fn recent_pacer_window_handles_a_single_decision_without_division_by_zero() {
        let mut cadence = SourceCadenceStats::default();
        cadence.record_pacer_decision(123, true);
        assert_eq!(cadence.recent_pacer_decision_counts(), (1, 0));
        assert_eq!(cadence.recent_pacer_accepted_fps(), 0.0);
    }

    #[test]
    fn frame_pacer_converts_144_hz_source_to_sixty_without_48_fps_aliasing() {
        let mut pacer = CaptureFramePacer::default();
        let source_interval_100ns = 10_000_000_i64 / 144;
        let accepted = (0_i64..144)
            .filter(|frame| pacer.should_accept(*frame * source_interval_100ns, 60))
            .count();

        assert_eq!(accepted, 60);
    }

    #[test]
    fn frame_pacer_preserves_sixty_fps_and_downsamples_to_thirty() {
        let mut sixty_to_sixty = CaptureFramePacer::default();
        let accepted_at_sixty = (0_i64..600)
            .filter(|frame| sixty_to_sixty.should_accept(*frame * 166_667, 60))
            .count();
        assert_eq!(accepted_at_sixty, 600);

        let mut sixty_to_thirty = CaptureFramePacer::default();
        let accepted_at_thirty = (0_i64..600)
            .filter(|frame| sixty_to_thirty.should_accept(*frame * 166_667, 30))
            .count();
        assert_eq!(accepted_at_thirty, 300);
    }

    #[test]
    fn frame_pacer_preserves_near_sixty_hz_source_with_timestamp_jitter() {
        let mut pacer = CaptureFramePacer::default();
        let mut timestamp = 0_i64;
        let mut accepted = 0;
        // Simulate a 59.94 Hz display whose timestamp intervals jitter around
        // 16.68 ms. Every source frame is valid output at a 60 FPS target.
        for frame in 0..600 {
            if frame > 0 {
                timestamp += if frame % 3 == 0 { 166_500 } else { 166_850 };
            }
            if pacer.should_accept(timestamp, 60) {
                accepted += 1;
            }
        }
        assert!(accepted >= 598, "accepted {accepted} of 600 source frames");
    }

    #[test]
    fn frame_pacer_keeps_uneven_frames_from_a_source_below_the_target() {
        // 50 FPS on average, but every other frame arrives late: 12 ms, 28 ms.
        let mut pacer = CaptureFramePacer::default();
        let mut timestamp = 0_i64;
        let mut accepted = 0;
        for frame in 0..500 {
            if frame > 0 {
                timestamp += if frame % 2 == 0 { 280_000 } else { 120_000 };
            }
            if pacer.should_accept(timestamp, 60) {
                accepted += 1;
            }
        }
        // Only the second frame is lost: it is early and no slot was missed yet.
        assert_eq!(accepted, 499);
    }

    #[test]
    fn frame_pacer_never_averages_above_the_target() {
        // Uneven 240 Hz source with a pause every second.
        let mut pacer = CaptureFramePacer::default();
        let mut timestamp = 0_i64;
        let mut accepted = Vec::new();
        for frame in 1..=2_400_i64 {
            timestamp += if frame % 240 == 0 { 900_000 } else { 41_667 };
            if pacer.should_accept(timestamp, 60) {
                accepted.push(timestamp);
            }
        }
        for window in accepted.windows(2) {
            assert!(window[1] - window[0] >= 166_666 / 3);
        }
        let most_in_one_second = accepted
            .iter()
            .map(|start| {
                accepted
                    .iter()
                    .filter(|value| **value >= *start && **value < start + 10_000_000)
                    .count()
            })
            .max()
            .unwrap_or(0);
        assert!(most_in_one_second <= 63, "{most_in_one_second} frames");
    }

    #[test]
    fn frame_pacer_rejects_duplicate_timestamps_and_does_not_burst_after_stalls() {
        let mut pacer = CaptureFramePacer::default();
        assert!(pacer.should_accept(0, 60));
        assert!(!pacer.should_accept(0, 60));
        assert!(!pacer.should_accept(100_000, 60));
        assert!(pacer.should_accept(200_000, 60));
        assert!(pacer.should_accept(2_000_000, 60));
        assert!(!pacer.should_accept(2_000_000, 60));
        assert!(!pacer.should_accept(2_000_001, 60));
    }

    const SIXTY_FPS_100NS: i64 = 166_666;

    #[test]
    fn idle_repeat_target_stays_behind_the_projected_source_clock() {
        let anchor = 1_000_000_000_i64;
        let elapsed = 20_000_000_i64;
        let projected_now = anchor + elapsed;
        assert_eq!(
            idle_repeat_target_timestamp_100ns(anchor, elapsed),
            projected_now - IDLE_REPEAT_SAFETY_LAG_100NS
        );
    }

    #[test]
    fn nothing_is_repeated_until_the_next_frame_slot_is_due() {
        assert_eq!(repeat_schedule(0, 100, SIXTY_FPS_100NS), None);
        assert_eq!(
            repeat_schedule(0, SIXTY_FPS_100NS - 1, SIXTY_FPS_100NS),
            None
        );
    }

    #[test]
    fn repeats_follow_the_configured_frame_cadence() {
        assert_eq!(
            repeat_schedule(0, SIXTY_FPS_100NS, SIXTY_FPS_100NS),
            Some((SIXTY_FPS_100NS, 1))
        );
        assert_eq!(
            repeat_schedule(0, SIXTY_FPS_100NS * 3, SIXTY_FPS_100NS),
            Some((SIXTY_FPS_100NS, 3))
        );
    }

    #[test]
    fn one_wake_up_never_queues_more_than_the_burst_limit() {
        let (first, count) = repeat_schedule(0, SIXTY_FPS_100NS * 100, SIXTY_FPS_100NS).unwrap();
        assert_eq!(first, SIXTY_FPS_100NS);
        assert_eq!(count, IDLE_REPEAT_MAX_BURST);
    }

    #[test]
    fn long_stalls_skip_ahead_instead_of_replaying_the_whole_gap() {
        let target = 600_000_000;
        let (first, count) = repeat_schedule(0, target, SIXTY_FPS_100NS).unwrap();
        assert!(first > target - 2 * SIXTY_FPS_100NS);
        assert!(count <= IDLE_REPEAT_MAX_BURST);
    }
}
