//! Encodes the captured images as H.264 on a thread of its own.
//!
//! The encoder comes from Windows (Media Foundation). clipzy tries one on the
//! graphics card that reads its surfaces directly, then one that takes images from
//! system memory, and last the software encoder.

mod discovery;
mod gop;
mod hardware;
mod media_types;
mod samples;
mod software;
mod telemetry;
mod worker;

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, mpsc};
use std::thread;
use std::thread::JoinHandle;
use std::time::Instant;

use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::HRESULT;
use windows_capture::d3d11::SendDirectX;

use media_types::note_encoder_failure;
use telemetry::EncoderTelemetry;
use worker::{encoder_worker, encoder_worker_gpu_surface};

use crate::gpu_scaler::GpuNv12PoolLedger;
use crate::nv12_buffer::PooledNv12Buffer;

pub use discovery::encoder_inventory_report;
pub use telemetry::EncoderStats;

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
                self.wake_worker();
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

    /// The encoder of the graphics card also waits for its own events, so a command alone
    /// does not wake it.
    fn wake_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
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
            Ok(()) => {
                self.wake_worker();
                Ok(true)
            }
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
        self.wake_worker();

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

#[cfg(test)]
mod tests;
