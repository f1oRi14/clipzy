//! Counters of the encoder for the log.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Aggregated encoder-pipeline measurements. These values are diagnostic only;
/// collecting them uses atomics and does not add per-frame logging or UI work.
#[derive(Default)]
pub(super) struct EncoderTelemetry {
    pub(super) accepted_frames: AtomicU64,
    pub(super) queue_full_drops: AtomicU64,
    pub(super) queue_depth: AtomicU64,
    pub(super) queue_depth_max: AtomicU64,
    pub(super) worker_frames_started: AtomicU64,
    pub(super) queue_wait_ns_total: AtomicU64,
    pub(super) queue_wait_ns_max: AtomicU64,
    pub(super) input_credit_wait_ns_total: AtomicU64,
    pub(super) input_credit_wait_ns_max: AtomicU64,
    pub(super) frame_prepare_ns_total: AtomicU64,
    pub(super) frame_prepare_ns_max: AtomicU64,
    pub(super) process_input_ns_total: AtomicU64,
    pub(super) process_input_ns_max: AtomicU64,
    pub(super) output_process_ns_total: AtomicU64,
    pub(super) output_process_ns_max: AtomicU64,
    pub(super) output_process_calls: AtomicU64,
    pub(super) output_samples: AtomicU64,
    pub(super) output_bytes: AtomicU64,
}

/// Read-only snapshot of the current encoder's diagnostic counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncoderStats {
    pub accepted_frames: u64,
    pub queue_full_drops: u64,
    pub queue_depth: u64,
    pub queue_depth_maximum: u64,
    pub worker_frames_started: u64,
    pub queue_wait_average_ms: f64,
    pub queue_wait_maximum_ms: f64,
    pub input_credit_wait_average_ms: f64,
    pub input_credit_wait_maximum_ms: f64,
    pub frame_prepare_average_ms: f64,
    pub frame_prepare_maximum_ms: f64,
    pub process_input_average_ms: f64,
    pub process_input_maximum_ms: f64,
    pub output_process_average_ms: f64,
    pub output_process_maximum_ms: f64,
    pub output_process_calls: u64,
    pub output_samples: u64,
    pub output_bytes: u64,
}

impl EncoderTelemetry {
    fn record_duration(total: &AtomicU64, maximum: &AtomicU64, started: Instant) {
        let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        total.fetch_add(elapsed_ns, Ordering::Relaxed);
        maximum.fetch_max(elapsed_ns, Ordering::Relaxed);
    }

    pub(super) fn record_queue_wait(&self, enqueued_at: Instant) {
        Self::record_duration(
            &self.queue_wait_ns_total,
            &self.queue_wait_ns_max,
            enqueued_at,
        );
        self.worker_frames_started.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_input_credit_wait(&self, started: Instant) {
        Self::record_duration(
            &self.input_credit_wait_ns_total,
            &self.input_credit_wait_ns_max,
            started,
        );
    }

    pub(super) fn record_frame_prepare(&self, started: Instant) {
        Self::record_duration(
            &self.frame_prepare_ns_total,
            &self.frame_prepare_ns_max,
            started,
        );
    }

    pub(super) fn record_process_input(&self, started: Instant) {
        Self::record_duration(
            &self.process_input_ns_total,
            &self.process_input_ns_max,
            started,
        );
    }

    pub(super) fn record_output_process(
        &self,
        started: Instant,
        sample_count: u64,
        byte_count: u64,
    ) {
        Self::record_duration(
            &self.output_process_ns_total,
            &self.output_process_ns_max,
            started,
        );
        self.output_process_calls.fetch_add(1, Ordering::Relaxed);
        self.output_samples
            .fetch_add(sample_count, Ordering::Relaxed);
        self.output_bytes.fetch_add(byte_count, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> EncoderStats {
        let accepted_frames = self.accepted_frames.load(Ordering::Relaxed);
        let worker_frames_started = self.worker_frames_started.load(Ordering::Relaxed);
        let output_process_calls = self.output_process_calls.load(Ordering::Relaxed);
        EncoderStats {
            accepted_frames,
            queue_full_drops: self.queue_full_drops.load(Ordering::Relaxed),
            queue_depth: self.queue_depth.load(Ordering::Relaxed),
            queue_depth_maximum: self.queue_depth_max.load(Ordering::Relaxed),
            worker_frames_started,
            queue_wait_average_ms: average_ms(&self.queue_wait_ns_total, worker_frames_started),
            queue_wait_maximum_ms: maximum_ms(&self.queue_wait_ns_max),
            input_credit_wait_average_ms: average_ms(
                &self.input_credit_wait_ns_total,
                worker_frames_started,
            ),
            input_credit_wait_maximum_ms: maximum_ms(&self.input_credit_wait_ns_max),
            frame_prepare_average_ms: average_ms(
                &self.frame_prepare_ns_total,
                worker_frames_started,
            ),
            frame_prepare_maximum_ms: maximum_ms(&self.frame_prepare_ns_max),
            process_input_average_ms: average_ms(
                &self.process_input_ns_total,
                worker_frames_started,
            ),
            process_input_maximum_ms: maximum_ms(&self.process_input_ns_max),
            output_process_average_ms: average_ms(
                &self.output_process_ns_total,
                output_process_calls,
            ),
            output_process_maximum_ms: maximum_ms(&self.output_process_ns_max),
            output_process_calls,
            output_samples: self.output_samples.load(Ordering::Relaxed),
            output_bytes: self.output_bytes.load(Ordering::Relaxed),
        }
    }
}

fn average_ms(total: &AtomicU64, count: u64) -> f64 {
    total.load(Ordering::Relaxed) as f64 / count.max(1) as f64 / 1_000_000.0
}

fn maximum_ms(maximum: &AtomicU64) -> f64 {
    maximum.load(Ordering::Relaxed) as f64 / 1_000_000.0
}
