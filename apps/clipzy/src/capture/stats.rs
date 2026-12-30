//! Counters of the capture for the log.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use parking_lot::Mutex;

pub(super) struct CaptureStats {
    pub(super) frames_received: AtomicU64,
    pub(super) readback_callback_ns_total: AtomicU64,
    pub(super) readback_callback_ns_max: AtomicU64,
    pub(super) readback_ready_age_ns_total: AtomicU64,
    pub(super) readback_ready_age_ns_max: AtomicU64,
    pub(super) gpu_copy_duration_ns_total: AtomicU64,
    pub(super) gpu_copy_duration_ns_max: AtomicU64,
    pub(super) gpu_copy_timing_samples: AtomicU64,
    pub(super) gpu_copy_timing_invalid_samples: AtomicU64,
    pub(super) readback_map_ns_total: AtomicU64,
    pub(super) readback_map_ns_max: AtomicU64,
    pub(super) readback_cpu_copy_ns_total: AtomicU64,
    pub(super) readback_cpu_copy_ns_max: AtomicU64,
    pub(super) readback_completed_frames: AtomicU64,
    pub(super) readback_submitted_frames: AtomicU64,
    pub(super) readback_ring_full_drops: AtomicU64,
    pub(super) warp_cpu_map_copy_frames: AtomicU64,
    pub(super) warp_cpu_map_copy_ns_total: AtomicU64,
    pub(super) warp_cpu_map_copy_ns_max: AtomicU64,
    pub(super) encoder_handoff_time_ns_total: AtomicU64,
    pub(super) encoder_handoff_time_ns_max: AtomicU64,
    pub(super) encoder_handoff_frames: AtomicU64,
    pub(super) on_first_frame: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CaptureStats {
    pub(super) fn record_duration(total: &AtomicU64, maximum: &AtomicU64, started: Instant) {
        let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        total.fetch_add(elapsed_ns, Ordering::Relaxed);
        maximum.fetch_max(elapsed_ns, Ordering::Relaxed);
    }

    pub(super) fn average_ms(total: &AtomicU64, frames: u64) -> f64 {
        total.load(Ordering::Relaxed) as f64 / frames.max(1) as f64 / 1_000_000.0
    }

    pub(super) fn maximum_ms(maximum: &AtomicU64) -> f64 {
        maximum.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }

    pub(super) fn new(on_first_frame: impl FnOnce() + Send + 'static) -> Self {
        Self {
            frames_received: AtomicU64::new(0),
            readback_callback_ns_total: AtomicU64::new(0),
            readback_callback_ns_max: AtomicU64::new(0),
            readback_ready_age_ns_total: AtomicU64::new(0),
            readback_ready_age_ns_max: AtomicU64::new(0),
            gpu_copy_duration_ns_total: AtomicU64::new(0),
            gpu_copy_duration_ns_max: AtomicU64::new(0),
            gpu_copy_timing_samples: AtomicU64::new(0),
            gpu_copy_timing_invalid_samples: AtomicU64::new(0),
            readback_map_ns_total: AtomicU64::new(0),
            readback_map_ns_max: AtomicU64::new(0),
            readback_cpu_copy_ns_total: AtomicU64::new(0),
            readback_cpu_copy_ns_max: AtomicU64::new(0),
            readback_completed_frames: AtomicU64::new(0),
            readback_submitted_frames: AtomicU64::new(0),
            readback_ring_full_drops: AtomicU64::new(0),
            warp_cpu_map_copy_frames: AtomicU64::new(0),
            warp_cpu_map_copy_ns_total: AtomicU64::new(0),
            warp_cpu_map_copy_ns_max: AtomicU64::new(0),
            encoder_handoff_time_ns_total: AtomicU64::new(0),
            encoder_handoff_time_ns_max: AtomicU64::new(0),
            encoder_handoff_frames: AtomicU64::new(0),
            on_first_frame: Mutex::new(Some(Box::new(on_first_frame))),
        }
    }

    pub(super) fn notify_first_frame(&self) {
        let callback = self.on_first_frame.lock().take();
        if let Some(callback) = callback {
            callback();
        }
    }
}
