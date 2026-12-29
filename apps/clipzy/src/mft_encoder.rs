//! Encodes the captured images as H.264 on a thread of its own.
//!
//! The encoder comes from Windows (Media Foundation). clipzy tries one on the
//! graphics card that reads its surfaces directly, then one that takes images from
//! system memory, and last the software encoder.

mod discovery;
mod hardware;
mod media_types;
mod samples;
mod software;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, mpsc};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    MF_VERSION, MFShutdown, MFStartup, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::HRESULT;
use windows_capture::d3d11::SendDirectX;

use discovery::{HardwareVendor, discover_h264_encoder_candidates};
use hardware::{
    AsyncMftH264Encoder, EncoderSignal, HELD_SAMPLES_TIMEOUT, HardwareInputFormat,
    HeldSampleRelease, PendingGpuPoolInput,
};
use media_types::note_encoder_failure;
use samples::{
    ReusableMftInputSample, bgra_to_nv12_into, create_gpu_nv12_input_sample_from_texture,
    create_nv12_input_sample_from_bgra, create_rgb32_input_sample,
    mft_allows_reusable_input_sample, nv12_output_size,
};
use software::MftH264Encoder;

use crate::encoded_segment::{H264Format, H264Sample, H264Segment, encode_segment};
use crate::gpu_scaler::GpuNv12PoolLedger;
use crate::nv12_buffer::PooledNv12Buffer;
use crate::thread_priority::{HardwareEncoderPriority, RealtimeTask, RealtimeThread};

pub use discovery::encoder_inventory_report;

const HNS_PER_SECOND: i64 = 10_000_000;
const MF_E_NOTACCEPTING_HR: HRESULT = HRESULT(0xC00D36B0_u32 as i32);

// Images waiting for the encoder: enough for a short stall, without using much
// memory at high resolutions.
const INPUT_QUEUE_MIN_CAPACITY: usize = 2;
const INPUT_QUEUE_MAX_CAPACITY: usize = 6;
const INPUT_QUEUE_MEMORY_BUDGET_BYTES: usize = 48 * 1024 * 1024;

/// Room for commands whose frame was replaced while it waited. They stay in the
/// queue until the worker skips them. Replacing slows down as the wait grows, so
/// even a stall of several seconds leaves far fewer; if they ever fill the queue
/// the new frame is discarded, as with any full queue.
const REPLACED_COMMAND_HEADROOM: usize = 64;

fn calculate_input_queue_capacity(width: u32, height: u32) -> usize {
    let frame_bytes = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if frame_bytes == 0 {
        return INPUT_QUEUE_MIN_CAPACITY;
    }
    (INPUT_QUEUE_MEMORY_BUDGET_BYTES / frame_bytes)
        .clamp(INPUT_QUEUE_MIN_CAPACITY, INPUT_QUEUE_MAX_CAPACITY)
}

#[derive(Debug)]
pub struct RawFrame {
    pub timestamp_100ns: i64,
    pub duration_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    /// Shared so the capture handler can keep the last frame and repeat it
    /// cheaply when the screen is static.
    pub bgra: std::sync::Arc<Vec<u8>>,
    /// Set when the graphics card already converted the image; `bgra` is empty then.
    pub nv12: Option<std::sync::Arc<PooledNv12Buffer>>,
}

/// An image that stays on the graphics card. `source_timestamp_100ns` identifies its
/// place in the surface pool; `encoder_timestamp_100ns` is its time in the video.
pub struct GpuEncoderSurfaceFrame {
    pub slot_index: usize,
    pub source_timestamp_100ns: i64,
    pub encoder_timestamp_100ns: i64,
    pub duration_100ns: i64,
    pub texture: SendDirectX<ID3D11Texture2D>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderSelection {
    SoftwareOnly,
    #[cfg(test)]
    HardwareOnly,
    /// Uses the software encoder if none on the graphics card can start.
    HardwarePreferred,
}

pub enum EncoderEvent {
    Gop {
        start_ms: u64,
        duration_ms: u64,
        payload: Vec<u8>,
    },
    Error(String),
    Backend {
        name: String,
        hardware: bool,
        nv12_input: bool,
        gpu_surface_input: bool,
    },
    Finished,
}

/// Aggregated encoder-pipeline measurements. These values are diagnostic only;
/// collecting them uses atomics and does not add per-frame logging or UI work.
#[derive(Default)]
struct EncoderTelemetry {
    accepted_frames: AtomicU64,
    queue_full_drops: AtomicU64,
    queue_depth: AtomicU64,
    queue_depth_max: AtomicU64,
    worker_frames_started: AtomicU64,
    queue_wait_ns_total: AtomicU64,
    queue_wait_ns_max: AtomicU64,
    input_credit_wait_ns_total: AtomicU64,
    input_credit_wait_ns_max: AtomicU64,
    frame_prepare_ns_total: AtomicU64,
    frame_prepare_ns_max: AtomicU64,
    process_input_ns_total: AtomicU64,
    process_input_ns_max: AtomicU64,
    output_process_ns_total: AtomicU64,
    output_process_ns_max: AtomicU64,
    output_process_calls: AtomicU64,
    output_samples: AtomicU64,
    output_bytes: AtomicU64,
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

    fn record_queue_wait(&self, enqueued_at: Instant) {
        Self::record_duration(
            &self.queue_wait_ns_total,
            &self.queue_wait_ns_max,
            enqueued_at,
        );
        self.worker_frames_started.fetch_add(1, Ordering::Relaxed);
    }

    fn record_input_credit_wait(&self, started: Instant) {
        Self::record_duration(
            &self.input_credit_wait_ns_total,
            &self.input_credit_wait_ns_max,
            started,
        );
    }

    fn record_frame_prepare(&self, started: Instant) {
        Self::record_duration(
            &self.frame_prepare_ns_total,
            &self.frame_prepare_ns_max,
            started,
        );
    }

    fn record_process_input(&self, started: Instant) {
        Self::record_duration(
            &self.process_input_ns_total,
            &self.process_input_ns_max,
            started,
        );
    }

    fn record_output_process(&self, started: Instant, sample_count: u64, byte_count: u64) {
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

    fn snapshot(&self) -> EncoderStats {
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

enum EncoderCommand {
    Frame {
        frame: RawFrame,
        enqueued_at: Instant,
    },
    GpuSurfaceFrame {
        frame: GpuEncoderSurfaceFrame,
        enqueued_at: Instant,
    },
    Stop,
    /// Diagnostic-only command used to exercise the runtime software fallback.
    #[cfg(test)]
    Fail,
}

/// Handle to the encoder thread, which owns every Media Foundation object.
pub struct VideoEncoder {
    input: SyncSender<EncoderCommand>,
    output: Receiver<EncoderEvent>,
    deferred_events: VecDeque<EncoderEvent>,
    worker: Option<JoinHandle<()>>,
    finished: bool,
    input_queue_capacity: usize,
    gpu_surface_mode: bool,
    telemetry: std::sync::Arc<EncoderTelemetry>,
}

impl VideoEncoder {
    pub fn start_with_selection(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop_seconds: u32,
        selection: EncoderSelection,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!(
                "The H.264 encoder requires non-zero even dimensions; received {width}x{height}"
            ));
        }
        if fps == 0 || bitrate == 0 {
            return Err("The H.264 encoder requires a positive frame rate and bitrate".to_owned());
        }

        let input_queue_capacity = calculate_input_queue_capacity(width, height);
        let (input_tx, input_rx) = mpsc::sync_channel(input_queue_capacity);
        // Events are small. With a limit, a full channel could block the thread
        // while capture waits for it to end.
        let (output_tx, output_rx) = mpsc::channel();
        let telemetry = std::sync::Arc::new(EncoderTelemetry::default());
        let worker_telemetry = std::sync::Arc::clone(&telemetry);
        let worker = thread::Builder::new()
            .name("clipzy-h264-mft".to_owned())
            .spawn(move || {
                if let Err(error) = encoder_worker(
                    width,
                    height,
                    fps,
                    bitrate,
                    gop_seconds,
                    selection,
                    input_rx,
                    output_tx.clone(),
                    worker_telemetry,
                ) {
                    tracing::error!(
                        %error,
                        backend = ?selection,
                        "The encoder stopped with an error"
                    );
                    note_encoder_failure();
                    let _ = output_tx.send(EncoderEvent::Error(error));
                }
                let _ = output_tx.send(EncoderEvent::Finished);
            })
            .map_err(|error| format!("Could not create H.264 encoder worker: {error}"))?;

        Ok(Self {
            input: input_tx,
            output: output_rx,
            deferred_events: VecDeque::new(),
            worker: Some(worker),
            finished: false,
            input_queue_capacity,
            gpu_surface_mode: false,
            telemetry,
        })
    }

    /// Starts an encoder that reads surfaces of `device` directly. If it fails later,
    /// capture goes on through system memory.
    pub fn start_gpu_surface_hardware_only(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop_seconds: u32,
        device: SendDirectX<ID3D11Device>,
        ledger: Arc<Mutex<GpuNv12PoolLedger>>,
        pool_capacity: usize,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!(
                "The GPU-surface H.264 encoder requires non-zero even dimensions; received {width}x{height}"
            ));
        }
        if fps == 0 || bitrate == 0 || pool_capacity == 0 {
            return Err(
                "The GPU-surface H.264 encoder requires positive FPS, bitrate, and pool capacity"
                    .to_owned(),
            );
        }

        let input_queue_capacity = pool_capacity;
        let (input_tx, input_rx) =
            mpsc::sync_channel(input_queue_capacity + REPLACED_COMMAND_HEADROOM);
        let (output_tx, output_rx) = mpsc::channel();
        let telemetry = std::sync::Arc::new(EncoderTelemetry::default());
        let worker_telemetry = std::sync::Arc::clone(&telemetry);
        let worker = thread::Builder::new()
            .name("clipzy-gpu-h264-mft".to_owned())
            .spawn(move || {
                if let Err(error) = encoder_worker_gpu_surface(
                    width,
                    height,
                    fps,
                    bitrate,
                    gop_seconds,
                    device,
                    ledger,
                    input_rx,
                    output_tx.clone(),
                    worker_telemetry,
                ) {
                    tracing::error!(%error, "The encoder stopped with an error");
                    note_encoder_failure();
                    let _ = output_tx.send(EncoderEvent::Error(error));
                }
                let _ = output_tx.send(EncoderEvent::Finished);
            })
            .map_err(|error| format!("Could not create GPU-surface H.264 worker: {error}"))?;

        Ok(Self {
            input: input_tx,
            output: output_rx,
            deferred_events: VecDeque::new(),
            worker: Some(worker),
            finished: false,
            input_queue_capacity,
            gpu_surface_mode: true,
            telemetry,
        })
    }

    /// The encoder thread has ended. Join it first so that its error is not missed.
    fn worker_failure_after_input_disconnect(&mut self, gpu_surface: bool) -> String {
        let worker_panicked = self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err());
        let mut worker_error = None;
        loop {
            match self.output.try_recv() {
                Ok(EncoderEvent::Error(message)) => {
                    if worker_error.is_none() {
                        worker_error = Some(message);
                    }
                }
                Ok(event) => self.deferred_events.push_back(event),
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }
        // Drop must not try to stop it again and hide the real error.
        self.finished = true;
        worker_error.unwrap_or_else(|| {
            if worker_panicked {
                if gpu_surface {
                    "GPU-surface H.264 encoder worker panicked".to_owned()
                } else {
                    "H.264 encoder worker panicked".to_owned()
                }
            } else if gpu_surface {
                "GPU-surface H.264 worker disconnected without reporting a cause".to_owned()
            } else {
                "H.264 encoder worker disconnected without reporting a cause".to_owned()
            }
        })
    }

    /// Non-blocking handoff. Capture is never held hostage by a slow encoder;
    /// the bounded queue drops a frame rather than growing without limit.
    pub fn submit(&mut self, frame: RawFrame) -> Result<bool, String> {
        if self.gpu_surface_mode {
            return Err("Cannot submit a CPU RawFrame to a GPU-surface encoder".to_owned());
        }
        let enqueued_at = Instant::now();
        // Reserve a queue slot in telemetry before publishing the command so
        // the worker cannot receive it before the depth increment is visible.
        let depth = self.telemetry.queue_depth.fetch_add(1, Ordering::Relaxed) + 1;
        self.telemetry
            .queue_depth_max
            .fetch_max(depth, Ordering::Relaxed);
        match self
            .input
            .try_send(EncoderCommand::Frame { frame, enqueued_at })
        {
            Ok(()) => {
                self.telemetry
                    .accepted_frames
                    .fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
            Err(TrySendError::Full(_)) => {
                self.telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                self.telemetry
                    .queue_full_drops
                    .fetch_add(1, Ordering::Relaxed);
                Ok(false)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                Err(self.worker_failure_after_input_disconnect(false))
            }
        }
    }

    /// Hands over a surface without waiting. Returns `false` if the queue is full; the
    /// surface still belongs to the caller then.
    pub fn submit_gpu_surface(&mut self, frame: GpuEncoderSurfaceFrame) -> Result<bool, String> {
        if !self.gpu_surface_mode {
            return Err("Cannot submit a GPU surface to a CPU-frame encoder".to_owned());
        }
        let enqueued_at = Instant::now();
        let depth = self.telemetry.queue_depth.fetch_add(1, Ordering::Relaxed) + 1;
        self.telemetry
            .queue_depth_max
            .fetch_max(depth, Ordering::Relaxed);
        match self
            .input
            .try_send(EncoderCommand::GpuSurfaceFrame { frame, enqueued_at })
        {
            Ok(()) => {
                self.telemetry
                    .accepted_frames
                    .fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
            Err(TrySendError::Full(_)) => {
                self.telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                self.telemetry
                    .queue_full_drops
                    .fetch_add(1, Ordering::Relaxed);
                Ok(false)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                Err(self.worker_failure_after_input_disconnect(true))
            }
        }
    }

    /// Reports that a frame accepted by `submit_gpu_surface` was replaced before
    /// the worker took it, so it no longer waits.
    pub fn note_replaced_gpu_surface(&self) {
        self.telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn input_queue_capacity(&self) -> usize {
        self.input_queue_capacity
    }

    pub fn stats(&self) -> EncoderStats {
        self.telemetry.snapshot()
    }

    /// Makes the encoder fail. Returns `false` if the queue was full.
    #[cfg(test)]
    pub fn inject_runtime_failure_for_test(&mut self) -> Result<bool, String> {
        match self
            .input
            .try_send(EncoderCommand::Fail)
        {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Disconnected(_)) => Err(
                "Cannot inject a runtime encoder failure because the worker is already disconnected"
                    .to_owned(),
            ),
        }
    }

    pub fn try_event(&mut self) -> Option<EncoderEvent> {
        self.deferred_events
            .pop_front()
            .or_else(|| self.output.try_recv().ok())
    }

    pub fn stop_and_drain(&mut self) -> Result<Vec<EncoderEvent>, String> {
        if self.finished {
            return Ok(Vec::new());
        }
        let stop_send_failed = self.input.send(EncoderCommand::Stop).is_err();

        // Read the pending events before joining: one may hold the real error.
        let mut events: Vec<EncoderEvent> = self.deferred_events.drain(..).collect();
        loop {
            match self.output.recv() {
                Ok(EncoderEvent::Finished) => break,
                Ok(event) => events.push(event),
                Err(_) => break,
            }
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| "H.264 encoder worker panicked".to_owned())?;
        }
        self.finished = true;
        if stop_send_failed
            && !events
                .iter()
                .any(|event| matches!(event, EncoderEvent::Error(_)))
        {
            return Err("H.264 encoder stopped before it could drain".to_owned());
        }
        Ok(events)
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        if self.finished {
            return;
        }

        // Stopping and dropping share the same steps.
        let shutdown_started = Instant::now();
        match self.stop_and_drain() {
            Ok(events) => {
                let gop_events = events
                    .iter()
                    .filter(|event| matches!(event, EncoderEvent::Gop { .. }))
                    .count();
                let worker_errors = events
                    .iter()
                    .filter(|event| matches!(event, EncoderEvent::Error(_)))
                    .count();
                if worker_errors == 0 {
                    tracing::debug!(
                        elapsed_ms = shutdown_started.elapsed().as_millis() as u64,
                        drained_gops = gop_events,
                        "Encoder stopped"
                    );
                } else {
                    tracing::warn!(
                        elapsed_ms = shutdown_started.elapsed().as_millis() as u64,
                        drained_gops = gop_events,
                        worker_errors,
                        "The encoder had already failed when it was stopped"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    elapsed_ms = shutdown_started.elapsed().as_millis() as u64,
                    "The encoder did not stop cleanly"
                );
            }
        }
    }
}

struct MfRuntime;

impl MfRuntime {
    fn start() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("Could not initialize MTA COM for H.264 MFT: {error}"))?;
        if let Err(error) = unsafe { MFStartup(MF_VERSION, 0) } {
            unsafe { CoUninitialize() };
            return Err(format!(
                "Could not start Media Foundation for H.264 MFT: {error}"
            ));
        }
        Ok(Self)
    }
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
        unsafe { CoUninitialize() };
    }
}

/// If the encoder fails, the surfaces it was using must not be reused.
struct GpuPoolFailureQuarantineGuard {
    ledger: Arc<Mutex<GpuNv12PoolLedger>>,
    armed: bool,
}

impl GpuPoolFailureQuarantineGuard {
    fn new(ledger: Arc<Mutex<GpuNv12PoolLedger>>) -> Self {
        Self {
            ledger,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn quarantine_now(&mut self) {
        if self.armed {
            self.ledger.lock().quarantine_busy_slots();
            self.armed = false;
        }
    }
}

impl Drop for GpuPoolFailureQuarantineGuard {
    fn drop(&mut self) {
        self.quarantine_now();
    }
}

struct EncodedPacket {
    sample: H264Sample,
}

struct GopAccumulator {
    format: H264Format,
    samples: Vec<H264Sample>,
}

impl GopAccumulator {
    fn new(format: H264Format) -> Self {
        Self {
            format,
            samples: Vec::new(),
        }
    }

    fn push(&mut self, sample: H264Sample) -> Result<Option<(u64, u64, Vec<u8>)>, String> {
        let mut completed = None;

        // When the software encoder cannot keep up, some images are dropped. The
        // previous one is extended to the next, so the player holds a picture
        // instead of finding a hole.
        if let Some(previous) = self.samples.last_mut() {
            let duration = sample
                .pts_100ns
                .checked_sub(previous.pts_100ns)
                .filter(|duration| *duration > 0)
                .ok_or_else(|| {
                    format!(
                        "H.264 encoder returned non-increasing presentation timestamps: previous PTS {}, current PTS {}",
                        previous.pts_100ns, sample.pts_100ns
                    )
                })?;
            previous.duration_100ns = duration;
        }

        if sample.keyframe && !self.samples.is_empty() {
            completed = Some(self.finish_current()?);
        }
        if self.samples.is_empty() && !sample.keyframe {
            // A GOP without an IDR cannot safely become the first item in the
            // rolling buffer. Wait until the encoder emits a clean point.
            return Ok(completed);
        }
        self.samples.push(sample);
        Ok(completed)
    }

    fn finish_current(&mut self) -> Result<(u64, u64, Vec<u8>), String> {
        let segment = H264Segment {
            format: self.format.clone(),
            samples: std::mem::take(&mut self.samples),
        };
        let start_ms = segment.start_ms()?;
        let duration_ms = segment.duration_ms()?;
        let payload = encode_segment(&segment)?;
        Ok((start_ms, duration_ms, payload))
    }

    fn finish_if_nonempty(&mut self) -> Result<Option<(u64, u64, Vec<u8>)>, String> {
        if self.samples.is_empty() {
            Ok(None)
        } else {
            self.finish_current().map(Some)
        }
    }
}

fn encoder_worker(
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_seconds: u32,
    selection: EncoderSelection,
    input: Receiver<EncoderCommand>,
    output: Sender<EncoderEvent>,
    telemetry: std::sync::Arc<EncoderTelemetry>,
) -> Result<(), String> {
    // The transform is constructed and destroyed on this thread; windows-rs
    // correctly marks IMFTransform !Send/!Sync, so no COM pointer crosses threads.
    let _runtime = MfRuntime::start()?;
    match selection {
        EncoderSelection::SoftwareOnly => encoder_worker_software(
            width,
            height,
            fps,
            bitrate,
            gop_seconds,
            input,
            output,
            telemetry,
        ),
        #[cfg(test)]
        EncoderSelection::HardwareOnly => encoder_worker_hardware(
            width,
            height,
            fps,
            bitrate,
            gop_seconds,
            input,
            output,
            telemetry,
        ),
        EncoderSelection::HardwarePreferred => {
            match AsyncMftH264Encoder::new(width, height, fps, bitrate, gop_seconds) {
                Ok(encoder) => {
                    encoder_worker_hardware_with_encoder(encoder, fps, input, output, telemetry)
                }
                Err(error) => {
                    tracing::warn!(%error, "No encoder on the graphics card works; using the software encoder");
                    encoder_worker_software(
                        width,
                        height,
                        fps,
                        bitrate,
                        gop_seconds,
                        input,
                        output,
                        telemetry,
                    )
                }
            }
        }
    }
}

fn encoder_worker_software(
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_seconds: u32,
    input: Receiver<EncoderCommand>,
    output: Sender<EncoderEvent>,
    telemetry: std::sync::Arc<EncoderTelemetry>,
) -> Result<(), String> {
    match discover_h264_encoder_candidates() {
        Ok(candidates) => {
            for candidate in &candidates {
                tracing::info!(
                    name = %candidate.name,
                    kind = candidate.kind.label(),
                    input_format = candidate.input_format,
                    vendor = candidate.vendor.map(HardwareVendor::label).unwrap_or("not applicable"),
                    vendor_id = candidate.vendor_id.as_deref().unwrap_or("not provided"),
                    "Encoder found"
                );
            }
        }
        Err(error) => {
            tracing::warn!(%error, "Could not list the encoders")
        }
    }
    let encoder = MftH264Encoder::new(width, height, fps, bitrate, gop_seconds)?;
    let _ = output.send(EncoderEvent::Backend {
        name: "Synchronous Media Foundation software H.264 MFT".to_owned(),
        hardware: false,
        nv12_input: false,
        gpu_surface_input: false,
    });
    let mut gops = GopAccumulator::new(encoder.format.clone());
    let reusable_input_allowed =
        mft_allows_reusable_input_sample(encoder.input_stream_flags, encoder.output_info.dwFlags);
    let reusable_input = if reusable_input_allowed {
        match nv12_output_size(width, height).and_then(ReusableMftInputSample::new) {
            Ok(sample) => Some(sample),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "The software encoder needs a new buffer per image"
                );
                None
            }
        }
    } else {
        None
    };

    while let Ok(command) = input.recv() {
        match command {
            EncoderCommand::Frame { frame, enqueued_at } => {
                telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                telemetry.record_queue_wait(enqueued_at);
                let prepare_started = Instant::now();
                let input_sample = if let Some(reusable) = reusable_input.as_ref() {
                    let length = nv12_output_size(frame.width, frame.height)?;
                    reusable.write(
                        length,
                        frame.timestamp_100ns,
                        frame.duration_100ns,
                        |destination| bgra_to_nv12_into(&frame, destination),
                    )?
                } else {
                    // Convert into the encoder's own buffer to save a copy.
                    create_nv12_input_sample_from_bgra(&frame)?
                };
                telemetry.record_frame_prepare(prepare_started);

                let process_input_started = Instant::now();
                match unsafe { encoder.transform.ProcessInput(0, &input_sample, 0) } {
                    Ok(()) => {
                        telemetry.record_process_input(process_input_started);
                    }
                    Err(error) if error.code() == MF_E_NOTACCEPTING_HR => {
                        // Keep output-drain time separate from ProcessInput time;
                        // both can be bottlenecks, but they are different stages.
                        telemetry.record_process_input(process_input_started);
                        let output_started = Instant::now();
                        let packets = encoder.drain_output()?;
                        record_software_output_batch(&telemetry, output_started, &packets);
                        for packet in packets {
                            if let Some((start_ms, duration_ms, payload)) =
                                gops.push(packet.sample)?
                            {
                                output
                                    .send(EncoderEvent::Gop {
                                        start_ms,
                                        duration_ms,
                                        payload,
                                    })
                                    .map_err(|_| {
                                        "Capture thread disconnected while receiving encoded GOPs"
                                            .to_owned()
                                    })?;
                            }
                        }
                        let retry_started = Instant::now();
                        unsafe { encoder.transform.ProcessInput(0, &input_sample, 0) }.map_err(
                            |retry| {
                                format!("H.264 MFT rejected input after draining output: {retry}")
                            },
                        )?;
                        telemetry.record_process_input(retry_started);
                    }
                    Err(error) => {
                        telemetry.record_process_input(process_input_started);
                        return Err(format!("Could not submit NV12 frame to H.264 MFT: {error}"));
                    }
                }

                let output_started = Instant::now();
                let packets = encoder.drain_output()?;
                record_software_output_batch(&telemetry, output_started, &packets);
                for packet in packets {
                    if let Some((start_ms, duration_ms, payload)) = gops.push(packet.sample)? {
                        output
                            .send(EncoderEvent::Gop {
                                start_ms,
                                duration_ms,
                                payload,
                            })
                            .map_err(|_| {
                                "Capture thread disconnected while receiving encoded GOPs"
                                    .to_owned()
                            })?;
                    }
                }
            }
            EncoderCommand::GpuSurfaceFrame { .. } => {
                return Err(
                    "GPU-surface command reached a CPU/system-memory encoder worker".to_owned(),
                );
            }
            #[cfg(test)]
            EncoderCommand::Fail => {
                return Err("Failure requested by a test".to_owned());
            }
            EncoderCommand::Stop => {
                unsafe {
                    encoder
                        .transform
                        .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                }
                .map_err(|error| format!("Could not drain H.264 MFT: {error}"))?;
                let output_started = Instant::now();
                let packets = encoder.drain_output()?;
                record_software_output_batch(&telemetry, output_started, &packets);
                for packet in packets {
                    if let Some((start_ms, duration_ms, payload)) = gops.push(packet.sample)? {
                        output
                            .send(EncoderEvent::Gop {
                                start_ms,
                                duration_ms,
                                payload,
                            })
                            .map_err(|_| {
                                "Capture thread disconnected while receiving final GOP".to_owned()
                            })?;
                    }
                }
                if let Some((start_ms, duration_ms, payload)) = gops.finish_if_nonempty()? {
                    output
                        .send(EncoderEvent::Gop {
                            start_ms,
                            duration_ms,
                            payload,
                        })
                        .map_err(|_| {
                            "Capture thread disconnected while receiving final GOP".to_owned()
                        })?;
                }
                break;
            }
        }
    }
    Ok(())
}

fn record_software_output_batch(
    telemetry: &EncoderTelemetry,
    started: Instant,
    packets: &[EncodedPacket],
) {
    let sample_count = packets.len() as u64;
    let byte_count: u64 = packets
        .iter()
        .map(|packet| packet.sample.data.len() as u64)
        .sum();
    telemetry.record_output_process(started, sample_count, byte_count);
}

#[cfg(test)]
fn encoder_worker_hardware(
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_seconds: u32,
    input: Receiver<EncoderCommand>,
    output: Sender<EncoderEvent>,
    telemetry: std::sync::Arc<EncoderTelemetry>,
) -> Result<(), String> {
    let encoder = AsyncMftH264Encoder::new(width, height, fps, bitrate, gop_seconds)?;
    encoder_worker_hardware_with_encoder(encoder, fps, input, output, telemetry)
}

fn encoder_worker_hardware_with_encoder(
    mut encoder: AsyncMftH264Encoder,
    fps: u32,
    input: Receiver<EncoderCommand>,
    output: Sender<EncoderEvent>,
    telemetry: std::sync::Arc<EncoderTelemetry>,
) -> Result<(), String> {
    output
        .send(EncoderEvent::Backend {
            name: encoder.backend_name.clone(),
            hardware: true,
            nv12_input: encoder.input_format == HardwareInputFormat::Nv12,
            gpu_surface_input: false,
        })
        .map_err(|_| {
            "Capture thread disconnected before hardware encoder startup completed".to_owned()
        })?;

    let mut gops: Option<GopAccumulator> = None;
    let mut pending_samples = Vec::new();
    // Some encoders return wrong timestamps. If they keep the order of the images,
    // the original ones can be restored.
    let mut pending_input_pts = VecDeque::<i64>::new();
    let mut last_submitted_input_pts = None::<i64>;
    let mut corrected_output_timestamps = 0u64;
    let mut received_frames = 0u64;
    if encoder.no_b_frames_guaranteed {
        tracing::info!("The encoder keeps the order of the images");
    } else {
        tracing::warn!("The encoder may reorder images; keeping its own timestamps");
    }
    let can_reuse_input =
        mft_allows_reusable_input_sample(encoder.input_stream_flags, encoder.output_info.dwFlags);
    let reusable_input = if can_reuse_input {
        let capacity = match encoder.input_format {
            HardwareInputFormat::Rgb32 => (encoder.width as usize)
                .checked_mul(encoder.height as usize)
                .and_then(|pixels| pixels.checked_mul(4)),
            HardwareInputFormat::Nv12 => nv12_output_size(encoder.width, encoder.height).ok(),
        }
        .ok_or_else(|| "hardware MFT reusable input buffer size overflow".to_owned())?;
        Some(ReusableMftInputSample::new(capacity)?)
    } else {
        None
    };

    while let Ok(command) = input.recv() {
        match command {
            EncoderCommand::Frame { frame, enqueued_at } => {
                telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                telemetry.record_queue_wait(enqueued_at);
                let input_credit_wait_started = Instant::now();
                let stream_id = loop {
                    if let Some(stream_id) = encoder.input_credits.pop_front() {
                        break stream_id;
                    }
                    let event = encoder.receive_event(Duration::from_secs(10))?;
                    if handle_hardware_event(
                        event,
                        &mut encoder,
                        &mut gops,
                        &mut pending_samples,
                        &mut pending_input_pts,
                        &mut corrected_output_timestamps,
                        fps,
                        &output,
                        &telemetry,
                    )? {
                        return Err(
                            "Hardware H.264 MFT reported drain completion before capture stopped"
                                .to_owned(),
                        );
                    }
                };
                telemetry.record_input_credit_wait(input_credit_wait_started);

                let prepare_started = Instant::now();
                let sample = if let Some(reusable) = reusable_input.as_ref() {
                    reusable.write_frame(&frame, encoder.input_format)?
                } else {
                    match encoder.input_format {
                        HardwareInputFormat::Rgb32 => create_rgb32_input_sample(&frame)?,
                        HardwareInputFormat::Nv12 => create_nv12_input_sample_from_bgra(&frame)?,
                    }
                };
                telemetry.record_frame_prepare(prepare_started);
                if last_submitted_input_pts
                    .is_some_and(|previous| frame.timestamp_100ns <= previous)
                {
                    return Err(format!(
                        "Hardware encoder received non-increasing input PTS: previous {:?}, current {}",
                        last_submitted_input_pts, frame.timestamp_100ns
                    ));
                }
                let process_input_started = Instant::now();
                unsafe { encoder.transform.ProcessInput(stream_id, &sample, 0) }.map_err(
                    |error| {
                        format!(
                            "Hardware H.264 MFT rejected captured frame {}: {error}",
                            received_frames + 1
                        )
                    },
                )?;
                telemetry.record_process_input(process_input_started);
                pending_input_pts.push_back(frame.timestamp_100ns);
                last_submitted_input_pts = Some(frame.timestamp_100ns);
                received_frames = received_frames.saturating_add(1);

                // Output may have arrived while the image was being converted.
                while let Some(event) = encoder.try_receive_event()? {
                    if handle_hardware_event(
                        event,
                        &mut encoder,
                        &mut gops,
                        &mut pending_samples,
                        &mut pending_input_pts,
                        &mut corrected_output_timestamps,
                        fps,
                        &output,
                        &telemetry,
                    )? {
                        return Err(
                            "Hardware H.264 MFT drained unexpectedly during active capture"
                                .to_owned(),
                        );
                    }
                }
            }
            EncoderCommand::GpuSurfaceFrame { .. } => {
                return Err(
                    "GPU-surface command reached a CPU/system-memory encoder worker".to_owned(),
                );
            }
            #[cfg(test)]
            EncoderCommand::Fail => {
                return Err("Failure requested by a test".to_owned());
            }
            EncoderCommand::Stop => {
                unsafe {
                    encoder
                        .transform
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                }
                .map_err(|error| {
                    format!("Could not signal end of stream to hardware H.264 MFT: {error}")
                })?;
                unsafe {
                    encoder
                        .transform
                        .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                }
                .map_err(|error| format!("Could not drain hardware H.264 MFT: {error}"))?;

                let drain_deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    if Instant::now() >= drain_deadline {
                        return Err(format!(
                            "Timed out draining hardware H.264 MFT after receiving {received_frames} captured frames"
                        ));
                    }
                    let event = encoder.receive_event(Duration::from_secs(10))?;
                    if handle_hardware_event(
                        event,
                        &mut encoder,
                        &mut gops,
                        &mut pending_samples,
                        &mut pending_input_pts,
                        &mut corrected_output_timestamps,
                        fps,
                        &output,
                        &telemetry,
                    )? {
                        encoder.drain_completed = true;
                        break;
                    }
                }

                if !pending_input_pts.is_empty() {
                    return Err(format!(
                        "Hardware H.264 MFT drain completed with {} accepted input frame(s) still unmatched to output samples",
                        pending_input_pts.len()
                    ));
                }
                if corrected_output_timestamps > 0 {
                    tracing::warn!(
                        corrected_output_timestamps,
                        "The encoder returned wrong timestamps; they were corrected"
                    );
                }

                if gops.is_none()
                    && !pending_samples.is_empty()
                    && let Some(format) = encoder.stream_format()?
                {
                    gops = Some(GopAccumulator::new(format));
                    for sample in pending_samples.drain(..) {
                        push_hardware_sample(sample, &mut gops, &output)?;
                    }
                }

                if let Some(accumulator) = gops.as_mut() {
                    if let Some((start_ms, duration_ms, payload)) =
                        accumulator.finish_if_nonempty()?
                    {
                        output
                            .send(EncoderEvent::Gop {
                                start_ms,
                                duration_ms,
                                payload,
                            })
                            .map_err(|_| {
                                "Capture thread disconnected while receiving final hardware GOP"
                                    .to_owned()
                            })?;
                    }
                } else if received_frames > 0 {
                    return Err("Hardware H.264 MFT produced no usable H.264 format/sequence header for captured frames".to_owned());
                }
                break;
            }
        }
    }

    Ok(())
}

/// Runs an encoder that reads surfaces straight from the graphics card.
fn encoder_worker_gpu_surface(
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_seconds: u32,
    device: SendDirectX<ID3D11Device>,
    ledger: Arc<Mutex<GpuNv12PoolLedger>>,
    input: Receiver<EncoderCommand>,
    output: Sender<EncoderEvent>,
    telemetry: std::sync::Arc<EncoderTelemetry>,
) -> Result<(), String> {
    // Capture is already running and may take surfaces while the encoder starts.
    let mut failure_guard = GpuPoolFailureQuarantineGuard::new(Arc::clone(&ledger));
    let _runtime = MfRuntime::start()?;
    // Pool surfaces return only when this thread runs, so a late wake-up here
    // drops frames.
    let _priority = RealtimeThread::enter(RealtimeTask::Capture);
    let _process_priority = HardwareEncoderPriority::enter();
    let device = device.0;
    let mut encoder =
        AsyncMftH264Encoder::new_gpu_surface(&device, width, height, fps, bitrate, gop_seconds)?;
    output
        .send(EncoderEvent::Backend {
            name: format!("{} — GPU-surface input", encoder.backend_name),
            hardware: true,
            nv12_input: true,
            gpu_surface_input: true,
        })
        .map_err(|_| "Capture thread disconnected before GPU encoder startup".to_owned())?;

    let mut gops: Option<GopAccumulator> = None;
    let mut pending_samples = Vec::<H264Sample>::new();
    let mut pending_by_pts = HashMap::<i64, PendingGpuPoolInput>::new();
    let mut submitted_frames = 0u64;
    let mut matched_outputs = 0u64;

    let holds_samples = encoder.holds_input_samples;
    let mut starved_since = None::<Instant>;

    let run_result = (|| -> Result<(), String> {
        loop {
            if holds_samples {
                let starved = ledger.lock().held_samples_starve_capture();
                if !starved {
                    starved_since = None;
                } else if starved_since.get_or_insert_with(Instant::now).elapsed()
                    > HELD_SAMPLES_TIMEOUT
                {
                    return Err(
                        "The hardware H.264 MFT does not return the GPU surfaces it has encoded"
                            .to_owned(),
                    );
                }
            }
            // Do not block here: the encoder may hold every surface while its output
            // waits to be read. With nothing in the encoder there is no output to wait
            // for.
            let wait = if pending_by_pts.is_empty() {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(2)
            };
            let command = match input.recv_timeout(wait) {
                Ok(command) => command,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    while let Some(event) = encoder.try_receive_event()? {
                        if handle_gpu_surface_hardware_event(
                            event,
                            &mut encoder,
                            &mut gops,
                            &mut pending_samples,
                            &mut pending_by_pts,
                            &ledger,
                            fps,
                            &output,
                            &telemetry,
                            &mut matched_outputs,
                        )? {
                            return Err(
                                "GPU encoder reported drain completion before Stop".to_owned()
                            );
                        }
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("GPU encoder input channel disconnected before Stop".to_owned());
                }
            };
            match command {
                EncoderCommand::GpuSurfaceFrame { frame, enqueued_at } => {
                    // From here on capture cannot replace this frame. A frame
                    // replaced earlier already left the queue depth.
                    let claimed = ledger
                        .lock()
                        .claim_for_encoder(frame.slot_index, frame.source_timestamp_100ns)?;
                    if !claimed {
                        continue;
                    }
                    telemetry.queue_depth.fetch_sub(1, Ordering::Relaxed);
                    telemetry.record_queue_wait(enqueued_at);
                    if pending_by_pts.contains_key(&frame.encoder_timestamp_100ns) {
                        return Err(format!(
                            "GPU encoder received duplicate input PTS {}",
                            frame.encoder_timestamp_100ns
                        ));
                    }

                    let credit_wait_started = Instant::now();
                    let stream_id = loop {
                        if let Some(stream_id) = encoder.input_credits.pop_front() {
                            break stream_id;
                        }
                        let event = encoder.receive_event(Duration::from_secs(10))?;
                        if handle_gpu_surface_hardware_event(
                            event,
                            &mut encoder,
                            &mut gops,
                            &mut pending_samples,
                            &mut pending_by_pts,
                            &ledger,
                            fps,
                            &output,
                            &telemetry,
                            &mut matched_outputs,
                        )? {
                            return Err(
                                "GPU encoder reported drain completion before capture stopped"
                                    .to_owned(),
                            );
                        }
                    };
                    telemetry.record_input_credit_wait(credit_wait_started);

                    let prepare_started = Instant::now();
                    let sample = create_gpu_nv12_input_sample_from_texture(
                        &frame.texture.0,
                        frame.encoder_timestamp_100ns,
                        frame.duration_100ns,
                        holds_samples.then(|| HeldSampleRelease {
                            ledger: Arc::clone(&ledger),
                            slot_index: frame.slot_index,
                            timestamp_100ns: frame.source_timestamp_100ns,
                        }),
                    )?;
                    telemetry.record_frame_prepare(prepare_started);

                    let process_input_started = Instant::now();
                    unsafe { encoder.transform.ProcessInput(stream_id, &sample, 0) }.map_err(
                        |error| {
                            format!(
                                "GPU H.264 MFT rejected WGC pool slot {} at PTS {}: {error}",
                                frame.slot_index, frame.encoder_timestamp_100ns
                            )
                        },
                    )?;
                    telemetry.record_process_input(process_input_started);

                    pending_by_pts.insert(
                        frame.encoder_timestamp_100ns,
                        PendingGpuPoolInput {
                            slot_index: frame.slot_index,
                            source_timestamp_100ns: frame.source_timestamp_100ns,
                            sample,
                        },
                    );
                    submitted_frames = submitted_frames.saturating_add(1);

                    // Process every event that has already arrived, but perform
                    // exactly one ProcessOutput for each HAVE_OUTPUT event.
                    while let Some(event) = encoder.try_receive_event()? {
                        if handle_gpu_surface_hardware_event(
                            event,
                            &mut encoder,
                            &mut gops,
                            &mut pending_samples,
                            &mut pending_by_pts,
                            &ledger,
                            fps,
                            &output,
                            &telemetry,
                            &mut matched_outputs,
                        )? {
                            return Err(
                                "GPU encoder drained unexpectedly during active capture".to_owned()
                            );
                        }
                    }
                }
                EncoderCommand::Frame { .. } => {
                    return Err("CPU RawFrame command reached the GPU-surface encoder".to_owned());
                }
                #[cfg(test)]
                EncoderCommand::Fail => {
                    return Err("Failure requested by a test".to_owned());
                }
                EncoderCommand::Stop => {
                    unsafe {
                        encoder
                            .transform
                            .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                    }
                    .map_err(|error| format!("Could not signal EOS to GPU H.264 MFT: {error}"))?;
                    unsafe {
                        encoder
                            .transform
                            .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                    }
                    .map_err(|error| format!("Could not drain GPU H.264 MFT: {error}"))?;

                    let drain_deadline = Instant::now() + Duration::from_secs(30);
                    loop {
                        if Instant::now() >= drain_deadline {
                            return Err(format!(
                                "Timed out draining GPU H.264 MFT after {submitted_frames} submitted frames and {matched_outputs} matched outputs"
                            ));
                        }
                        let event = encoder.receive_event(Duration::from_secs(10))?;
                        if handle_gpu_surface_hardware_event(
                            event,
                            &mut encoder,
                            &mut gops,
                            &mut pending_samples,
                            &mut pending_by_pts,
                            &ledger,
                            fps,
                            &output,
                            &telemetry,
                            &mut matched_outputs,
                        )? {
                            encoder.drain_completed = true;
                            break;
                        }
                    }

                    if !pending_by_pts.is_empty() {
                        return Err(format!(
                            "GPU H.264 drain completed with {} unmatched input surfaces",
                            pending_by_pts.len()
                        ));
                    }
                    if matched_outputs != submitted_frames {
                        return Err(format!(
                            "GPU H.264 output count mismatch: submitted {submitted_frames}, matched {matched_outputs}"
                        ));
                    }

                    if gops.is_none()
                        && !pending_samples.is_empty()
                        && let Some(format) = encoder.stream_format()?
                    {
                        gops = Some(GopAccumulator::new(format));
                        for sample in pending_samples.drain(..) {
                            push_hardware_sample(sample, &mut gops, &output)?;
                        }
                    }
                    if let Some(accumulator) = gops.as_mut() {
                        if let Some((start_ms, duration_ms, payload)) =
                            accumulator.finish_if_nonempty()?
                        {
                            output
                                .send(EncoderEvent::Gop {
                                    start_ms,
                                    duration_ms,
                                    payload,
                                })
                                .map_err(|_| {
                                    "Capture disconnected while receiving final GPU GOP".to_owned()
                                })?;
                        }
                    } else if submitted_frames > 0 {
                        return Err(
                            "GPU H.264 MFT produced no usable H.264 sequence header/GOP".to_owned()
                        );
                    }

                    let snapshot = ledger.lock().snapshot();
                    // An encoder that holds samples may keep the last ones until
                    // it is shut down.
                    if holds_samples {
                        failure_guard.disarm();
                        break;
                    }
                    if snapshot.free_slots != snapshot.capacity
                        || snapshot.busy_slots != 0
                        || snapshot.quarantined_slots != 0
                        || snapshot.released_count != submitted_frames
                    {
                        return Err(format!(
                            "GPU encoder pool did not recover after drain: {} free, {} busy, {} quarantined, {} released for {submitted_frames} inputs",
                            snapshot.free_slots,
                            snapshot.busy_slots,
                            snapshot.quarantined_slots,
                            snapshot.released_count
                        ));
                    }
                    failure_guard.disarm();
                    break;
                }
            }
        }
        Ok(())
    })();

    if run_result.is_err() {
        failure_guard.quarantine_now();
        // The encoder's Drop implementation shuts down the MFT. Outstanding
        // ledger slots stay quarantined regardless of shutdown success.
    }
    run_result
}

fn handle_gpu_surface_hardware_event(
    event: EncoderSignal,
    encoder: &mut AsyncMftH264Encoder,
    gops: &mut Option<GopAccumulator>,
    pending_samples: &mut Vec<H264Sample>,
    pending_by_pts: &mut HashMap<i64, PendingGpuPoolInput>,
    ledger: &Arc<Mutex<GpuNv12PoolLedger>>,
    fps: u32,
    output: &Sender<EncoderEvent>,
    telemetry: &EncoderTelemetry,
    matched_outputs: &mut u64,
) -> Result<bool, String> {
    match event {
        EncoderSignal::NeedInput(stream_id) => encoder.input_credits.push_back(stream_id),
        EncoderSignal::HaveOutput => {
            let output_started = Instant::now();
            let sample = encoder.take_output_sample(fps)?.ok_or_else(|| {
                "GPU H.264 MFT signalled HAVE_OUTPUT without an output sample".to_owned()
            })?;
            let pts = sample.pts_100ns;
            let pending = pending_by_pts.remove(&pts).ok_or_else(|| {
                format!("GPU H.264 output PTS {pts} has no corresponding submitted input surface")
            })?;
            if encoder.holds_input_samples {
                ledger
                    .lock()
                    .hold_matched_output(pending.slot_index, pending.source_timestamp_100ns)?;
                #[cfg(test)]
                encoder.keep_sample_for_test(&pending.sample);
                // Frees the surface now, or when the encoder drops its own
                // reference. The ledger must not be locked here.
                drop(pending.sample);
            } else {
                drop(pending.sample);
                ledger
                    .lock()
                    .release_matched_output(pending.slot_index, pending.source_timestamp_100ns)?;
            }
            telemetry.record_output_process(output_started, 1, sample.data.len() as u64);
            *matched_outputs = (*matched_outputs).saturating_add(1);

            if gops.is_none() {
                pending_samples.push(sample);
                if let Some(format) = encoder.stream_format()? {
                    *gops = Some(GopAccumulator::new(format));
                    for pending in pending_samples.drain(..) {
                        push_hardware_sample(pending, gops, output)?;
                    }
                }
            } else {
                push_hardware_sample(sample, gops, output)?;
            }
        }
        EncoderSignal::DrainComplete => return Ok(true),
        EncoderSignal::Other => {}
    }
    Ok(false)
}

fn handle_hardware_event(
    event: EncoderSignal,
    encoder: &mut AsyncMftH264Encoder,
    gops: &mut Option<GopAccumulator>,
    pending_samples: &mut Vec<H264Sample>,
    pending_input_pts: &mut VecDeque<i64>,
    corrected_output_timestamps: &mut u64,
    fps: u32,
    output: &Sender<EncoderEvent>,
    telemetry: &EncoderTelemetry,
) -> Result<bool, String> {
    match event {
        EncoderSignal::NeedInput(stream_id) => {
            encoder.input_credits.push_back(stream_id);
        }
        EncoderSignal::HaveOutput => {
            // One event allows one `ProcessOutput` call. A second one can fail with
            // E_UNEXPECTED, so this must not loop as with the software encoder.
            let output_started = Instant::now();
            let sample = encoder.take_output_sample(fps)?;
            let (sample_count, byte_count) = sample
                .as_ref()
                .map_or((0, 0), |sample| (1, sample.data.len() as u64));
            telemetry.record_output_process(output_started, sample_count, byte_count);
            if let Some(mut sample) = sample {
                let input_pts_100ns = pending_input_pts.pop_front().ok_or_else(|| {
                    format!(
                        "Hardware H.264 MFT produced output PTS {} without a pending accepted input frame",
                        sample.pts_100ns
                    )
                })?;
                let mft_output_pts_100ns = sample.pts_100ns;
                if reconcile_hardware_output_timestamp(
                    &mut sample,
                    input_pts_100ns,
                    encoder.no_b_frames_guaranteed,
                ) {
                    *corrected_output_timestamps = corrected_output_timestamps.saturating_add(1);
                    if *corrected_output_timestamps <= 3 {
                        tracing::warn!(
                            mft_output_pts_100ns,
                            input_pts_100ns,
                            correction_number = *corrected_output_timestamps,
                            "The encoder returned a wrong timestamp; correcting it"
                        );
                    }
                }
                if gops.is_none() {
                    pending_samples.push(sample);
                    if let Some(format) = encoder.stream_format()? {
                        *gops = Some(GopAccumulator::new(format));
                        for pending in pending_samples.drain(..) {
                            push_hardware_sample(pending, gops, output)?;
                        }
                    }
                } else {
                    push_hardware_sample(sample, gops, output)?;
                }
            }
        }
        EncoderSignal::DrainComplete => return Ok(true),
        EncoderSignal::Other => {}
    }
    Ok(false)
}

/// Restores the time of an encoded image. Only valid if the encoder keeps the
/// order of the images.
fn reconcile_hardware_output_timestamp(
    sample: &mut H264Sample,
    input_pts_100ns: i64,
    no_b_frames_guaranteed: bool,
) -> bool {
    if no_b_frames_guaranteed && sample.pts_100ns != input_pts_100ns {
        sample.pts_100ns = input_pts_100ns;
        true
    } else {
        false
    }
}

fn push_hardware_sample(
    sample: H264Sample,
    gops: &mut Option<GopAccumulator>,
    output: &Sender<EncoderEvent>,
) -> Result<(), String> {
    let accumulator = gops
        .as_mut()
        .ok_or_else(|| "Hardware GOP accumulator was not initialized".to_owned())?;
    if let Some((start_ms, duration_ms, payload)) = accumulator.push(sample)? {
        output
            .send(EncoderEvent::Gop {
                start_ms,
                duration_ms,
                payload,
            })
            .map_err(|_| "Capture thread disconnected while receiving hardware GOPs".to_owned())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        media_types::no_b_frames_are_guaranteed,
        samples::{
            MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG, MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG,
            MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG,
            bgra_to_nv12, copy_bgra_rows_to_rgb32,
        },
        *,
    };
    use clipzy_core::{BufferLimits, CircularBuffer};
    use windows::Win32::{
        Graphics::Direct3D11::D3D11_BIND_VIDEO_ENCODER,
        Media::MediaFoundation::{
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
            MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video,
            MFNominalRange_16_235, MFVideoFormat_NV12, MFVideoTransferMatrix_BT709,
        },
    };
    use windows_core::Interface;
    /// A flat picture whose brightness changes with every frame.
    fn flat_nv12_frame(width: u32, height: u32, frame_index: u32) -> Vec<u8> {
        let luma_size = width as usize * height as usize;
        let mut bytes = vec![16 + (frame_index * 3 % 220) as u8; luma_size * 3 / 2];
        bytes[luma_size..].fill(if frame_index.is_multiple_of(2) {
            96
        } else {
            160
        });
        bytes
    }
    #[test]
    fn gpu_pool_failure_guard_quarantines_busy_slots_on_drop() {
        let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(2).unwrap()));
        {
            let mut pool = ledger.lock();
            let slot = pool.try_acquire().unwrap();
            pool.mark_ready(slot, 42).unwrap();
            pool.mark_submitted(slot, 42).unwrap();
        }

        {
            let _guard = GpuPoolFailureQuarantineGuard::new(ledger.clone());
        }

        let snapshot = ledger.lock().snapshot();
        assert_eq!(snapshot.busy_slots, 0);
        assert_eq!(snapshot.free_slots, 1);
        assert_eq!(snapshot.quarantined_slots, 1);
        assert_eq!(snapshot.released_count, 0);
    }

    #[test]
    fn reusable_input_sample_requires_explicit_mft_ownership_contract() {
        let no_addref = MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG;
        let provides_output_samples = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG;
        let can_provide_output_samples = MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG;

        assert!(mft_allows_reusable_input_sample(
            no_addref,
            provides_output_samples
        ));
        assert!(mft_allows_reusable_input_sample(
            no_addref,
            can_provide_output_samples
        ));
        assert!(!mft_allows_reusable_input_sample(
            0,
            provides_output_samples
        ));
        assert!(!mft_allows_reusable_input_sample(
            no_addref | MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG,
            provides_output_samples,
        ));
        assert!(!mft_allows_reusable_input_sample(no_addref, 0));
    }

    #[test]
    fn encoder_telemetry_snapshot_reports_queue_and_output_counters() {
        let telemetry = EncoderTelemetry::default();
        telemetry.accepted_frames.store(4, Ordering::Relaxed);
        telemetry.queue_full_drops.store(2, Ordering::Relaxed);
        telemetry.queue_depth.store(3, Ordering::Relaxed);
        telemetry.queue_depth_max.store(5, Ordering::Relaxed);
        telemetry.worker_frames_started.store(3, Ordering::Relaxed);
        telemetry.output_process_calls.store(5, Ordering::Relaxed);
        telemetry.output_samples.store(4, Ordering::Relaxed);
        telemetry.output_bytes.store(12_345, Ordering::Relaxed);

        let snapshot = telemetry.snapshot();
        assert_eq!(snapshot.accepted_frames, 4);
        assert_eq!(snapshot.queue_full_drops, 2);
        assert_eq!(snapshot.queue_depth, 3);
        assert_eq!(snapshot.queue_depth_maximum, 5);
        assert_eq!(snapshot.worker_frames_started, 3);
        assert_eq!(snapshot.output_process_calls, 5);
        assert_eq!(snapshot.output_samples, 4);
        assert_eq!(snapshot.output_bytes, 12_345);
    }

    #[test]
    fn active_baseline_profile_guarantees_no_b_frames_without_codec_api_support() {
        assert!(no_b_frames_are_guaranteed(Some(66), false, false));
        assert!(!no_b_frames_are_guaranteed(None, false, false));
    }

    #[test]
    fn high_and_main_profiles_require_a_zero_b_frame_guarantee() {
        for profile in [Some(100), Some(77), None] {
            assert!(!no_b_frames_are_guaranteed(profile, false, false));
            assert!(no_b_frames_are_guaranteed(profile, false, true));
        }
        assert!(no_b_frames_are_guaranteed(Some(100), true, false));
        assert!(no_b_frames_are_guaranteed(Some(77), true, false));
        assert!(no_b_frames_are_guaranteed(None, true, false));
    }

    /// Run on a PC with a hardware encoder:
    /// `cargo test -p clipzy hardware_encoder_keeps -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a hardware H.264 encoder"]
    fn hardware_encoder_keeps_input_order_and_timestamps() {
        check_encoder_output(EncoderSelection::HardwareOnly);
    }

    /// Windows N editions may lack this encoder, so it is not a default test.
    #[test]
    #[ignore = "needs the Windows software H.264 encoder"]
    fn software_encoder_keeps_input_order_and_timestamps() {
        check_encoder_output(EncoderSelection::SoftwareOnly);
    }

    /// Sends frames much faster than the encoder accepts them, so waiting frames
    /// are replaced all the time, and checks that every frame of the saved clip
    /// shows its own picture:
    /// `cargo test -p clipzy replaced_gpu_frames -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a hardware H.264 encoder that accepts GPU surfaces"]
    fn replaced_gpu_frames_never_mix_pictures_or_timestamps() {
        for held in ["0", "4"] {
            // SAFETY: hardware tests run one at a time, and the encoder thread
            // starts afterwards.
            unsafe { std::env::set_var("CLIPZY_TEST_HELD_SAMPLES", held) };
            println!("samples held after their output: {held}");
            check_replaced_gpu_frames();
        }
        unsafe { std::env::remove_var("CLIPZY_TEST_HELD_SAMPLES") };
    }

    /// An encoder that never returns its surfaces must fail, so that capture
    /// changes to the other input path, instead of leaving the clip frozen.
    #[test]
    #[ignore = "needs a hardware H.264 encoder that accepts GPU surfaces"]
    fn an_encoder_that_keeps_every_surface_is_given_up() {
        use crate::gpu_scaler::GpuNv12Converter;

        // SAFETY: as above.
        unsafe { std::env::set_var("CLIPZY_TEST_HELD_SAMPLES", "1000") };
        let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
        let multithread: windows::Win32::Graphics::Direct3D11::ID3D11Multithread =
            context.cast().unwrap();
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let converter = GpuNv12Converter::new(&device, &context, 1_280, 720, 60).unwrap();
        let surfaces: Vec<_> = (0..12)
            .map(|_| {
                converter
                    .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                    .unwrap()
            })
            .collect();
        let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(12).unwrap()));
        let mut encoder = VideoEncoder::start_gpu_surface_hardware_only(
            1_280,
            720,
            60,
            17_777_777,
            2,
            SendDirectX::new(device.clone()),
            Arc::clone(&ledger),
            12,
        )
        .unwrap();
        let started = Instant::now();
        let mut failure = None;
        let mut timestamp = 0;
        while failure.is_none() && started.elapsed() < Duration::from_secs(8) {
            let slot = ledger.lock().try_acquire();
            if let Some(slot) = slot {
                ledger.lock().mark_ready(slot, timestamp).unwrap();
                let _ = encoder.submit_gpu_surface(GpuEncoderSurfaceFrame {
                    slot_index: slot,
                    source_timestamp_100ns: timestamp,
                    encoder_timestamp_100ns: timestamp,
                    duration_100ns: 166_667,
                    texture: SendDirectX::new(surfaces[slot].texture().clone()),
                });
                timestamp += 166_667;
            }
            while let Some(event) = encoder.try_event() {
                if let EncoderEvent::Error(error) = event {
                    failure = Some(error);
                }
            }
            thread::sleep(Duration::from_millis(16));
        }
        unsafe { std::env::remove_var("CLIPZY_TEST_HELD_SAMPLES") };
        println!("{failure:?} after {:?}", started.elapsed());
        assert!(
            failure
                .unwrap()
                .contains("does not return the GPU surfaces")
        );
        assert_eq!(ledger.lock().try_acquire(), None);
    }

    fn check_replaced_gpu_frames() {
        use crate::gpu_scaler::GpuNv12Converter;
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

        const FRAMES: i64 = 900;
        const INTERVAL: i64 = 166_667;
        const POOL: usize = 12;
        const SHADES: i64 = 20;
        let (width, height) = (1_920_u32, 1_080_u32);
        let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
        let multithread: ID3D11Multithread = context.cast().unwrap();
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let converter = GpuNv12Converter::new(&device, &context, width, height, 60).unwrap();
        let surfaces: Vec<_> = (0..POOL)
            .map(|_| {
                converter
                    .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                    .unwrap()
            })
            .collect();
        let mut desc = converter.output_desc();
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        let (mut source, mut target) = (None, None);
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut source))
                .unwrap();
            device
                .CreateRenderTargetView(source.as_ref().unwrap(), None, Some(&mut target))
                .unwrap();
        }
        let (source, target) = (source.unwrap(), target.unwrap());
        let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(POOL).unwrap()));
        let mut encoder = VideoEncoder::start_gpu_surface_hardware_only(
            width,
            height,
            60,
            40_000_000,
            2,
            SendDirectX::new(device.clone()),
            Arc::clone(&ledger),
            POOL,
        )
        .unwrap();

        let mut expected = std::collections::BTreeSet::new();
        let mut waiting = [0_i64; POOL];
        let (mut replaced, mut discarded) = (0, 0);
        for index in 0..FRAMES {
            let timestamp = index * INTERVAL;
            // A pause now and then lets the encoder catch up, as in a game.
            if index % 300 == 299 {
                std::thread::sleep(Duration::from_millis(250));
            }
            let slot = {
                let mut pool = ledger.lock();
                match pool.try_acquire() {
                    Some(slot) => slot,
                    None => match pool.try_replace_waiting(timestamp) {
                        Some(replacement) => {
                            assert!(expected.remove(&waiting[replacement.slot]));
                            encoder.note_replaced_gpu_surface();
                            replaced += 1;
                            replacement.slot
                        }
                        None => {
                            discarded += 1;
                            std::thread::sleep(Duration::from_micros(300));
                            continue;
                        }
                    },
                }
            };
            let shade = (index % SHADES) as f32 / SHADES as f32;
            unsafe { context.ClearRenderTargetView(&target, &[shade, shade, shade, 1.0]) };
            converter.convert_into(&source, &surfaces[slot]).unwrap();
            converter.flush();
            ledger.lock().mark_ready(slot, timestamp).unwrap();
            assert!(
                encoder
                    .submit_gpu_surface(GpuEncoderSurfaceFrame {
                        slot_index: slot,
                        source_timestamp_100ns: timestamp,
                        encoder_timestamp_100ns: timestamp,
                        duration_100ns: INTERVAL,
                        texture: SendDirectX::new(surfaces[slot].texture().clone()),
                    })
                    .unwrap()
            );
            waiting[slot] = timestamp;
            expected.insert(timestamp);
        }

        let mut buffer = CircularBuffer::new(BufferLimits {
            retention_ms: 60_000,
            memory_bytes: 256 * 1024 * 1024,
            disk_bytes: 64 * 1024 * 1024,
        })
        .unwrap();
        let mut timestamps = Vec::new();
        for event in encoder.stop_and_drain().unwrap() {
            match event {
                EncoderEvent::Backend { name, .. } => println!("{name}"),
                EncoderEvent::Gop { payload, .. } => {
                    let segment = crate::encoded_segment::decode_segment(&payload).unwrap();
                    timestamps.extend(segment.samples.iter().map(|sample| sample.pts_100ns));
                    buffer
                        .push_segment(
                            segment.start_ms().unwrap(),
                            segment.duration_ms().unwrap(),
                            true,
                            payload.clone(),
                        )
                        .unwrap();
                }
                EncoderEvent::Error(error) => panic!("{error}"),
                EncoderEvent::Finished => {}
            }
        }
        println!(
            "{FRAMES} frames: {} encoded, {replaced} replaced, {discarded} discarded",
            timestamps.len()
        );
        assert!(replaced > 50, "the test did not saturate the encoder");
        assert_eq!(timestamps, expected.into_iter().collect::<Vec<_>>());
        assert_eq!(encoder.stats().queue_depth, 0);

        // Decode the clip: each picture must be the one its timestamp says.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mp4");
        let end_ms = buffer.latest_end_ms().unwrap();
        let snapshot = buffer.snapshot_range(0, end_ms).unwrap();
        crate::remux::remux_snapshot(&snapshot, None, None, &path, 100, 100).unwrap();
        let _runtime = MfRuntime::start().unwrap();
        let file = windows::core::HSTRING::from(path.as_os_str());
        const VIDEO: u32 = 0xFFFF_FFFC;
        let mut wrong = 0;
        let mut decoded = 0;
        unsafe {
            let reader = MFCreateSourceReaderFromURL(&file, None).unwrap();
            let media_type = MFCreateMediaType().unwrap();
            media_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .unwrap();
            media_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .unwrap();
            reader
                .SetCurrentMediaType(VIDEO, None, &media_type)
                .unwrap();
            while decoded < timestamps.len() {
                let (mut flags, mut sample) = (0, None);
                reader
                    .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .unwrap();
                let Some(sample) = sample else {
                    assert_eq!(flags & 2, 0, "clip ended after {decoded} frames");
                    continue;
                };
                let buffer = sample.ConvertToContiguousBuffer().unwrap();
                let (mut data, mut length) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
                let luma = f64::from(*data.add(length as usize / 3));
                buffer.Unlock().unwrap();
                let shade = (timestamps[decoded] / INTERVAL % SHADES) as f64 / SHADES as f64;
                if (luma - (16.0 + 219.0 * shade)).abs() > 4.0 {
                    wrong += 1;
                }
                decoded += 1;
            }
        }
        assert_eq!(wrong, 0, "of {decoded} pictures");
    }
    fn check_encoder_output(selection: EncoderSelection) {
        const FRAMES: i64 = 240;
        const INTERVAL: i64 = 166_667;
        let (width, height) = (1_280_u32, 720_u32);
        let mut encoder =
            VideoEncoder::start_with_selection(width, height, 60, 17_777_777, 2, selection)
                .unwrap();
        for index in 0..FRAMES {
            let mut bgra = vec![255_u8; (width * height * 4) as usize];
            for (offset, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (offset as i64 % 1_280, offset as i64 / 1_280);
                pixel[0] = ((x + index * 9) ^ y) as u8;
                pixel[1] = ((x - index * 5) * y / 64) as u8;
                pixel[2] = (y + index * 3) as u8;
            }
            let bgra = std::sync::Arc::new(bgra);
            while !encoder
                .submit(RawFrame {
                    timestamp_100ns: index * INTERVAL,
                    duration_100ns: INTERVAL,
                    width,
                    height,
                    row_pitch: width * 4,
                    bgra: std::sync::Arc::clone(&bgra),
                    nv12: None,
                })
                .unwrap()
            {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let mut buffer = CircularBuffer::new(BufferLimits {
            retention_ms: 10_000,
            memory_bytes: 64 * 1024 * 1024,
            disk_bytes: 64 * 1024 * 1024,
        })
        .unwrap();
        let mut timestamps = Vec::new();
        for event in encoder.stop_and_drain().unwrap() {
            match event {
                EncoderEvent::Backend { name, .. } => println!("{name}"),
                EncoderEvent::Gop { payload, .. } => {
                    let segment = crate::encoded_segment::decode_segment(&payload).unwrap();
                    // The Windows software encoder ignores the description, so
                    // the MP4 check below covers both encoders.
                    let color =
                        crate::h264_sps::sps_color_description(&segment.format.sequence_header);
                    println!("stream color description: {color:?}");
                    assert!(matches!(color, None | Some((false, [1, 1, 1]))));
                    buffer
                        .push_segment(
                            segment.start_ms().unwrap(),
                            segment.duration_ms().unwrap(),
                            true,
                            payload.clone(),
                        )
                        .unwrap();
                    println!(
                        "profile {} with {} samples",
                        segment.format.profile,
                        segment.samples.len()
                    );
                    timestamps.extend(segment.samples.iter().map(|sample| sample.pts_100ns));
                }
                EncoderEvent::Error(error) => panic!("{error}"),
                EncoderEvent::Finished => {}
            }
        }
        let expected: Vec<i64> = (0..FRAMES).map(|index| index * INTERVAL).collect();
        assert_eq!(timestamps, expected);

        // Save a real clip and let Windows read back its color description.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mp4");
        let snapshot = buffer.snapshot_range(500, 3_500).unwrap();
        let report = crate::remux::remux_snapshot(&snapshot, None, None, &path, 100, 100).unwrap();
        assert_eq!(report.duration_ms, 3_000);
        // A press right after startup saves a short clip from the first frame.
        assert_eq!(buffer.continuous_start_ms(), Some(0));
        let short_path = directory.path().join("short.mp4");
        let short = buffer.snapshot_range(0, 1_200).unwrap();
        let report =
            crate::remux::remux_snapshot(&short, None, None, &short_path, 100, 100).unwrap();
        assert_eq!(report.duration_ms, 1_200);
        let _runtime = MfRuntime::start().unwrap();
        let file = windows::core::HSTRING::from(path.as_os_str());
        const VIDEO: u32 = 0xFFFF_FFFC;
        unsafe {
            let reader = MFCreateSourceReaderFromURL(&file, None).unwrap();
            let native = reader.GetNativeMediaType(VIDEO, 0).unwrap();
            assert_eq!(
                native.GetUINT32(&MF_MT_YUV_MATRIX).unwrap(),
                MFVideoTransferMatrix_BT709.0 as u32
            );
            assert_eq!(
                native.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap(),
                MFNominalRange_16_235.0 as u32
            );
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
                .unwrap();
            assert!(sample.is_some());
        }
    }

    #[test]
    fn input_queue_capacity_scales_with_frame_memory() {
        assert_eq!(calculate_input_queue_capacity(1920, 1080), 6);
        assert_eq!(calculate_input_queue_capacity(2560, 1440), 3);
        assert_eq!(calculate_input_queue_capacity(3840, 2160), 2);
        assert_eq!(
            calculate_input_queue_capacity(0, 1080),
            INPUT_QUEUE_MIN_CAPACITY
        );
    }

    #[test]
    fn converts_a_solid_bgra_frame_to_nv12() {
        let frame = RawFrame {
            timestamp_100ns: 0,
            duration_100ns: 166_667,
            width: 2,
            height: 2,
            row_pitch: 8,
            bgra: std::sync::Arc::new(vec![
                0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
            ]),
            nv12: None,
        };
        let nv12 = bgra_to_nv12(&frame).unwrap();
        assert_eq!(nv12.len(), 6);
        assert!(nv12[0..4].iter().all(|value| *value == nv12[0]));
    }

    #[test]
    fn cpu_conversion_uses_bt709_studio_range() {
        for (red, green, blue, expected) in [
            (255, 255, 255, [235, 128, 128]),
            (0, 0, 0, [16, 128, 128]),
            (128, 128, 128, [126, 128, 128]),
            (220, 40, 40, [83, 110, 207]),
            (40, 180, 60, [138, 89, 71]),
            (40, 60, 220, [74, 200, 113]),
            (224, 172, 140, [171, 109, 152]),
        ] {
            let nv12 = bgra_to_nv12(&RawFrame {
                timestamp_100ns: 0,
                duration_100ns: 166_667,
                width: 2,
                height: 2,
                row_pitch: 8,
                bgra: std::sync::Arc::new([blue, green, red, 255].repeat(4)),
                nv12: None,
            })
            .unwrap();
            for (actual, expected) in [nv12[0], nv12[4], nv12[5]].into_iter().zip(expected) {
                assert!(
                    (i32::from(actual) - expected).abs() <= 2,
                    "RGB {red},{green},{blue} became {nv12:?}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn direct_nv12_writer_matches_allocating_converter_with_padded_bgra_rows() {
        let frame = RawFrame {
            timestamp_100ns: 123,
            duration_100ns: 166_667,
            width: 2,
            height: 2,
            row_pitch: 12,
            bgra: std::sync::Arc::new(vec![
                0, 0, 255, 255, 0, 255, 0, 255, 11, 12, 13, 14, 255, 0, 0, 255, 255, 255, 255, 255,
                21, 22, 23, 24,
            ]),
            nv12: None,
        };
        let expected = bgra_to_nv12(&frame).unwrap();
        let mut destination = vec![0_u8; expected.len() + 8];
        bgra_to_nv12_into(&frame, &mut destination).unwrap();
        assert_eq!(&destination[..expected.len()], expected.as_slice());
        assert!(
            destination[expected.len()..]
                .iter()
                .all(|value| *value == 0)
        );
    }

    #[test]
    fn direct_nv12_writer_rejects_short_destination() {
        let frame = RawFrame {
            timestamp_100ns: 0,
            duration_100ns: 166_667,
            width: 2,
            height: 2,
            row_pitch: 8,
            bgra: std::sync::Arc::new(vec![0; 16]),
            nv12: None,
        };
        assert!(bgra_to_nv12_into(&frame, &mut [0_u8; 5]).is_err());
    }

    #[test]
    fn preconverted_nv12_is_copied_without_reading_bgra() {
        let expected = vec![16, 32, 48, 64, 128, 128];
        let mut pooled = PooledNv12Buffer::acquire(expected.len());
        pooled.as_mut_slice().copy_from_slice(&expected);
        let frame = RawFrame {
            timestamp_100ns: 0,
            duration_100ns: 166_667,
            width: 2,
            height: 2,
            row_pitch: 0,
            bgra: std::sync::Arc::new(Vec::new()),
            nv12: Some(std::sync::Arc::new(pooled)),
        };
        let mut destination = [0_u8; 6];
        bgra_to_nv12_into(&frame, &mut destination).unwrap();
        assert_eq!(destination.as_slice(), expected.as_slice());
    }

    #[test]
    fn rgb32_packing_uses_tight_rows_without_changing_pixels() {
        let source = vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
        let mut destination = vec![0; source.len()];
        copy_bgra_rows_to_rgb32(&source, 8, 2, 2, &mut destination).unwrap();
        assert_eq!(destination, source);
    }

    #[test]
    fn rgb32_packing_removes_row_padding_without_changing_pixels() {
        let source = vec![
            1, 2, 3, 255, 4, 5, 6, 255, 90, 91, 92, 93, 7, 8, 9, 255, 10, 11, 12, 255, 94, 95, 96,
            97,
        ];
        let mut destination = vec![0; 16];
        copy_bgra_rows_to_rgb32(&source, 12, 2, 2, &mut destination).unwrap();
        assert_eq!(
            destination,
            vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
    }

    #[test]
    fn rgb32_packing_rejects_truncated_or_short_stride_frames() {
        let mut destination = vec![0; 16];
        assert!(copy_bgra_rows_to_rgb32(&[0; 8], 8, 2, 2, &mut destination).is_err());
        assert!(copy_bgra_rows_to_rgb32(&[0; 16], 7, 2, 2, &mut destination).is_err());
    }

    #[test]
    fn hardware_probe_frame_has_valid_nv12_layout() {
        for frame_index in [6, 7] {
            let bytes = flat_nv12_frame(640, 360, frame_index);
            let y_size = 640 * 360;
            let expected_chroma = if frame_index & 1 == 0 { 96 } else { 160 };

            assert_eq!(bytes.len(), y_size * 3 / 2);
            assert!(bytes[..y_size].iter().any(|value| *value != 128));
            assert!(
                bytes[y_size..]
                    .iter()
                    .all(|value| *value == expected_chroma)
            );
        }
    }

    #[test]
    fn hardware_output_pts_uses_fifo_input_time_when_no_b_frames_are_confirmed() {
        let mut sample = H264Sample {
            pts_100ns: 0,
            duration_100ns: 166_667,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x65],
        };

        assert!(reconcile_hardware_output_timestamp(
            &mut sample,
            333_334,
            true,
        ));
        assert_eq!(sample.pts_100ns, 333_334);
    }

    #[test]
    fn hardware_output_pts_is_not_rewritten_without_no_b_frame_guarantee() {
        let mut sample = H264Sample {
            pts_100ns: 500_000,
            duration_100ns: 166_667,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x65],
        };

        assert!(!reconcile_hardware_output_timestamp(
            &mut sample,
            333_334,
            false,
        ));
        assert_eq!(sample.pts_100ns, 500_000);
    }

    #[test]
    fn gop_accumulator_holds_frames_across_dropped_capture_intervals() {
        let format = H264Format {
            width: 2,
            height: 2,
            frame_rate: 60,
            bitrate: 1_000_000,
            profile: 66,
            level: 30,
            sequence_header: vec![0, 0, 0, 1, 0x67],
        };
        let mut gops = GopAccumulator::new(format);
        let sample = |pts_100ns, keyframe| H264Sample {
            pts_100ns,
            duration_100ns: 166_667,
            keyframe,
            data: vec![0, 0, 0, 1, 0x65],
        };

        assert!(gops.push(sample(0, true)).unwrap().is_none());
        assert!(gops.push(sample(166_667, false)).unwrap().is_none());
        assert!(gops.push(sample(800_000, false)).unwrap().is_none());

        // The next IDR arrives at 1 second. The last picture must remain on
        // screen until that point even though several capture frames were lost.
        let completed = gops.push(sample(10_000_000, true)).unwrap().unwrap();
        assert_eq!(completed.0, 0);
        assert_eq!(completed.1, 1_000);

        let segment = crate::encoded_segment::decode_segment(&completed.2).unwrap();
        assert_eq!(segment.samples[0].duration_100ns, 166_667);
        assert_eq!(segment.samples[1].duration_100ns, 633_333);
        assert_eq!(segment.samples[2].duration_100ns, 9_200_000);
    }

    #[test]
    fn gop_accumulator_rejects_non_monotonic_encoder_timestamps() {
        let format = H264Format {
            width: 2,
            height: 2,
            frame_rate: 60,
            bitrate: 1_000_000,
            profile: 66,
            level: 30,
            sequence_header: vec![0, 0, 0, 1, 0x67],
        };
        let mut gops = GopAccumulator::new(format);
        let sample = |pts_100ns| H264Sample {
            pts_100ns,
            duration_100ns: 166_667,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x65],
        };

        gops.push(sample(1_000_000)).unwrap();
        let error = gops.push(sample(900_000)).unwrap_err();
        assert!(error.contains("non-increasing presentation timestamps"));
    }
}
