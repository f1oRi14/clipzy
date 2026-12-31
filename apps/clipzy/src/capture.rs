//! Turns screen images into the encoded video of the rolling replay.

mod border;
mod cadence;
mod engine;
mod gpu_route;
mod idle;
mod memory_route;
mod options;
mod readback;
mod source;
mod stats;
mod status;

use std::{
    any::Any,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use clipzy_core::CircularBuffer;
use parking_lot::Mutex;
use windows::Win32::Graphics::{
    Direct3D11::D3D11_CREATE_DEVICE_VIDEO_SUPPORT, Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
};
use windows_capture::{
    capture::{Context, GraphicsCaptureApiHandler},
    d3d11::D3dDeviceType,
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
};

pub use border::{
    capture_border_can_be_hidden, has_package_identity, request_borderless_access,
    set_yellow_border_fix, wait_for_borderless_access,
};
use cadence::{CaptureFramePacer, SourceCadenceStats, SourceTimestampSmoother};
pub use engine::{CaptureEngineEvent, CapturePowerEvent, WindowsCaptureEngine};
use gpu_route::{GpuFrameSource, start_gpu_surface_encoder};
use idle::IdleRepeat;
use options::automatic_bitrate;
pub use options::{CaptureOptions, capture_options_changed};
use readback::ReusableStagingReadback;
use source::ScreenFrame;
use stats::CaptureStats;

use crate::{
    gpu_scaler::{
        GpuNv12Converter, GpuNv12PoolLedger, GpuNv12Surface, GpuScaler, scaled_output_dimensions,
    },
    mft_encoder::{EncoderEvent, EncoderSelection, VideoEncoder},
};

/// Set to 0 to send frames to the encoder through system memory.
const GPU_SURFACE_ROUTE_OVERRIDE_ENV: &str = "CLIPZY_GPU_SURFACE";

fn gpu_surface_env_value_enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "auto" | "prefer"
    )
}

/// Frames go straight from the GPU to the encoder unless the variable says no.
fn gpu_surface_capture_preferred_from_env(value: Option<&str>) -> bool {
    value.map(gpu_surface_env_value_enabled).unwrap_or(true)
}

fn gpu_surface_capture_preferred() -> bool {
    let value = std::env::var(GPU_SURFACE_ROUTE_OVERRIDE_ENV).ok();
    gpu_surface_capture_preferred_from_env(value.as_deref())
}

/// Bounded number of NV12 surfaces between WGC and the encoder. A demanding game
/// can hold the encoder back for a few hundred milliseconds. Real sessions with
/// six surfaces still lost up to 11 frames per stall, nearly always 6 or fewer.
/// Twelve cost about 37 MB of video memory at 1080p. Larger outputs keep fewer
/// to bound that memory. In a longer stall the pool fills up and new frames
/// replace waiting ones (`GpuNv12PoolLedger::try_replace_waiting`).
fn gpu_surface_pool_capacity(width: u32, height: u32) -> usize {
    match u64::from(width) * u64::from(height) {
        0..=2_073_600 => 12,        // up to 1920x1080
        2_073_601..=3_686_400 => 8, // up to 2560x1440
        _ => 4,
    }
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_owned()
    } else {
        "non-string panic payload".to_owned()
    }
}

struct CaptureFlags {
    stats: Arc<CaptureStats>,
    width: u32,
    height: u32,
    options: CaptureOptions,
    prefer_gpu_surface: bool,
    buffer: Arc<Mutex<CircularBuffer>>,
}

struct RollingBufferCapture {
    stats: Arc<CaptureStats>,
    warp_device: bool,
    session_started: Instant,
    /// Time zero of the video. A new session continues the timeline of the
    /// previous one.
    timeline_origin_100ns: Option<i64>,
    source_cadence: SourceCadenceStats,
    timestamp_smoother: SourceTimestampSmoother,
    frame_pacer: CaptureFramePacer,
    /// The session ended because the screen changed to a higher resolution.
    screen_outgrew_session: bool,
    paced_frames_accepted: u64,
    paced_frames_dropped: u64,
    last_status_at: Instant,
    last_status_encoder_accepted_frames: u64,
    last_status_encoder_output_samples: u64,
    encoder: VideoEncoder,
    readback: Option<ReusableStagingReadback>,
    /// GPU downscaler, present only when the selected resolution is smaller
    /// than the monitor and the video processor supports BGRA8.
    gpu_scaler: Option<GpuScaler>,
    /// BGRA-to-NV12 video processor, used only when the hardware
    /// encoder negotiated NV12 input.
    gpu_nv12_converter: Option<GpuNv12Converter>,
    gpu_nv12_enabled: bool,
    gpu_nv12_path_logged: bool,
    /// The encoder is asked to read images directly from the graphics card.
    gpu_surface_requested: bool,
    gpu_surface_enabled: bool,
    gpu_surfaces: Option<Vec<GpuNv12Surface>>,
    gpu_pool_ledger: Option<Arc<Mutex<GpuNv12PoolLedger>>>,

    /// Keeps the replay timeline moving while WGC is silent (static screen).
    idle: IdleRepeat,
    options: CaptureOptions,
    width: u32,
    height: u32,
    buffer: Arc<Mutex<CircularBuffer>>,
    frames_dropped: u64,
    late_source_timestamp_drops: u64,
    gpu_surface_pool_empty_drops: u64,
    /// Waiting frames that gave their surface to a newer one during a stall.
    gpu_surface_replaced_frames: u64,
    encoder_submit_rejected_drops: u64,
    backend_transition_drops: u64,
    idle_repeat_frames_attempted: u64,
    idle_repeat_frames_deferred_backpressure: u64,
    readback_frames_dropped: u64,
    encoder_backend: String,
    encoder_backend_is_hardware: bool,
    software_fallback_used: bool,
}

impl RollingBufferCapture {
    fn collect_encoder_events(
        &mut self,
        events: impl IntoIterator<Item = EncoderEvent>,
    ) -> Result<(), String> {
        for event in events {
            match event {
                EncoderEvent::Gop {
                    start_ms,
                    duration_ms,
                    payload,
                } => {
                    let mut buffer = self.buffer.lock();
                    let sequence = buffer
                        .push_segment(start_ms, duration_ms, true, payload)
                        .map_err(|error| format!("Could not store encoded video: {error}"))?;
                    if let Some(error) = buffer.take_storage_failure() {
                        tracing::warn!(
                            %error,
                            "The replay does not fit in memory and the disk cannot hold the rest; keeping only the newest footage"
                        );
                    }
                    tracing::info!(
                        sequence,
                        start_ms,
                        duration_ms,
                        gop_count = buffer.segment_count(),
                        ram_bytes = buffer.memory_bytes(),
                        disk_bytes = buffer.disk_bytes(),
                        "Stored encoded video"
                    );
                }
                EncoderEvent::Backend {
                    name,
                    hardware,
                    nv12_input,
                    gpu_surface_input,
                } => {
                    self.encoder_backend_is_hardware = hardware;
                    let gpu_converter_available = self.gpu_nv12_converter.is_some();
                    self.gpu_surface_enabled =
                        self.gpu_surface_requested && hardware && nv12_input && gpu_surface_input;
                    self.gpu_nv12_enabled =
                        hardware && nv12_input && gpu_converter_available && !gpu_surface_input;
                    self.encoder_backend = name;
                    tracing::info!(
                        backend = %self.encoder_backend,
                        hardware,
                        nv12_input,
                        gpu_surface_input,
                        gpu_converter_available,
                        gpu_surface_enabled = self.gpu_surface_enabled,
                        gpu_nv12_enabled = self.gpu_nv12_enabled,
                        "Encoder ready"
                    );
                    if self.gpu_surface_requested && !self.gpu_surface_enabled {
                        return Err(
                            "The encoder did not accept images from the graphics card".to_owned()
                        );
                    }
                    if hardware && nv12_input && !gpu_converter_available {
                        tracing::warn!(
                            "The graphics card cannot convert colors; the processor does it"
                        );
                    }
                }
                EncoderEvent::Error(message) => return Err(message),
                EncoderEvent::Finished => {}
            }
        }
        Ok(())
    }

    fn poll_encoder(&mut self) -> Result<bool, String> {
        let mut fallback_performed = false;
        while let Some(event) = self.encoder.try_event() {
            match event {
                EncoderEvent::Error(message) => {
                    self.fallback_to_software(&message)?;
                    // The new encoder reports itself with its own `Backend` event.
                    fallback_performed = true;
                    break;
                }
                EncoderEvent::Backend {
                    name,
                    hardware,
                    nv12_input,
                    gpu_surface_input,
                } if self.gpu_surface_requested
                    && !(hardware && nv12_input && gpu_surface_input) =>
                {
                    let reason = format!(
                        "The selected encoder {name} does not support the requested D3D11 GPU-surface input mode (hardware={hardware}, NV12={nv12_input}, GPU surfaces={gpu_surface_input})"
                    );
                    self.fallback_to_software(&reason)?;
                    fallback_performed = true;
                    break;
                }
                event => self.collect_encoder_events(std::iter::once(event))?,
            }
        }
        Ok(fallback_performed)
    }

    fn fallback_to_software(&mut self, reason: &str) -> Result<(), String> {
        let was_gpu_surface_path = self.gpu_surface_requested;
        if !self.encoder_backend_is_hardware && !was_gpu_surface_path {
            return Err(reason.to_owned());
        }
        if self.software_fallback_used {
            return Err(format!(
                "The software fallback encoder also failed after a hardware encoder error: {reason}"
            ));
        }

        tracing::error!(
            hardware_backend = %self.encoder_backend,
            %reason,
            "The encoder failed; trying another one"
        );

        // After the direct route comes the same hardware through system memory, and
        // only then the software encoder.
        let replacement_selection = if was_gpu_surface_path {
            EncoderSelection::HardwarePreferred
        } else {
            EncoderSelection::SoftwareOnly
        };
        let replacement = VideoEncoder::start_with_selection(
            self.width,
            self.height,
            self.options.frame_rate,
            self.options.bitrate,
            self.options.gop_seconds(),
            replacement_selection,
        )
        .map_err(|error| {
            format!(
                "Hardware H.264 encoder failed ({reason}) and the compatible fallback encoder could not start: {error}"
            )
        })?;

        // Pending GPU readbacks belong to the old encoder/timeline. Let their
        // EVENT queries complete, but never submit those frames to the new MFT.
        if let Some(readback) = self.readback.as_mut() {
            self.readback_frames_dropped += readback.discard_pending_frames();
        }

        // The images inside the old encoder are lost. The replay keeps the rest.
        let failed_encoder = std::mem::replace(&mut self.encoder, replacement);
        drop(failed_encoder);
        // The old encoder is gone and nothing uses its surfaces any more.
        self.gpu_surface_requested = false;
        self.gpu_surface_enabled = false;
        self.gpu_surfaces = None;
        self.gpu_pool_ledger = None;
        self.buffer.lock().start_recording();

        self.session_started = Instant::now();
        self.source_cadence = SourceCadenceStats::default();
        self.timestamp_smoother = SourceTimestampSmoother::default();
        self.frame_pacer = CaptureFramePacer::default();
        self.idle = IdleRepeat::default();
        self.last_status_at = Instant::now();
        let replacement_stats = self.encoder.stats();
        self.last_status_encoder_accepted_frames = replacement_stats.accepted_frames;
        self.last_status_encoder_output_samples = replacement_stats.output_samples;
        self.encoder_backend = if was_gpu_surface_path {
            "Hardware-preferred system-memory H.264 MFT (GPU-surface fallback starting)".to_owned()
        } else {
            "Synchronous Media Foundation software H.264 MFT (runtime fallback starting)".to_owned()
        };
        self.encoder_backend_is_hardware = false;
        self.gpu_nv12_enabled = false;
        if was_gpu_surface_path {
            tracing::warn!(
                %reason,
                "Sending images through system memory for the rest of this session"
            );
        } else {
            self.software_fallback_used = true;
            tracing::warn!(
                %reason,
                "Using the software encoder for the rest of this session"
            );
        }

        Ok(())
    }

    /// The timeline starts at the first image that reaches the encoder. Copies
    /// through system memory arrive late, so it is not always the newest one.
    fn encoder_timeline_origin_candidate(&self, source_timestamp_100ns: i64) -> i64 {
        self.timeline_origin_100ns.unwrap_or(source_timestamp_100ns)
    }

    fn commit_encoder_timeline_origin(&mut self, source_timestamp_100ns: i64) {
        let origin = *self
            .timeline_origin_100ns
            .get_or_insert(source_timestamp_100ns);
        self.buffer.lock().set_timeline_origin_100ns(origin);
    }

    fn stop_encoder(&mut self) -> Result<(), String> {
        let events = self.encoder.stop_and_drain()?;
        self.collect_encoder_events(events)?;
        if self.gpu_surface_requested {
            let snapshot = self
                .gpu_pool_ledger
                .as_ref()
                .ok_or_else(|| {
                    "GPU-surface mode lost its ownership ledger during drain".to_owned()
                })?
                .lock()
                .snapshot();
            if snapshot.free_slots != snapshot.capacity
                || snapshot.busy_slots != 0
                || snapshot.quarantined_slots != 0
                || snapshot.released_count != self.encoder.stats().output_samples
            {
                return Err(format!(
                    "GPU surface pool did not fully recover after encoder drain: {} free, {} busy, {} quarantined, {} released, {} MFT outputs",
                    snapshot.free_slots,
                    snapshot.busy_slots,
                    snapshot.quarantined_slots,
                    snapshot.released_count,
                    self.encoder.stats().output_samples
                ));
            }
        }
        Ok(())
    }
}

impl GraphicsCaptureApiHandler for RollingBufferCapture {
    type Flags = CaptureFlags;
    type Error = String;

    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let device_creation_flags = unsafe { context.device.GetCreationFlags() };
        let d3d11_video_support = device_creation_flags & D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 != 0;
        let warp_device = context.device_type == D3dDeviceType::Warp;
        tracing::info!(
            device_creation_flags,
            d3d11_video_support,
            d3d11_device_type = if warp_device {
                "WARP software rasterizer"
            } else {
                "hardware driver"
            },
            warp_force_override = std::env::var_os("WINDOWS_CAPTURE_FORCE_WARP")
                .is_some_and(|value| value.to_string_lossy() == "1"),
            "WGC D3D11 device creation capabilities"
        );
        match crate::hardware_diagnostics::inspect_d3d11_device(&context.device) {
            Ok(adapter) => tracing::info!(
                adapter_name = %adapter.adapter_name,
                adapter_vendor = adapter.vendor_name,
                adapter_vendor_id = format!("0x{:04X}", adapter.vendor_id),
                adapter_device_id = format!("0x{:04X}", adapter.device_id),
                adapter_subsystem_id = format!("0x{:08X}", adapter.subsystem_id),
                adapter_revision = format!("0x{:02X}", adapter.revision),
                adapter_pci_id = %adapter.pci_ids(),
                adapter_dedicated_video_memory_mib = adapter.dedicated_video_memory_mib,
                adapter_dedicated_system_memory_mib = adapter.dedicated_system_memory_mib,
                adapter_shared_system_memory_mib = adapter.shared_system_memory_mib,
                d3d_feature_level = adapter.feature_level_name(),
                d3d_feature_level_raw = format!("0x{:04X}", adapter.feature_level),
                "Capturing with this graphics card"
            ),
            Err(error) => tracing::warn!(
                %error,
                "Could not identify the graphics card"
            ),
        }
        if warp_device {
            tracing::warn!("There is no usable graphics card; the processor does all the work");
        }
        let flags = context.flags;
        let (width, height, gpu_scaler) = match scaled_output_dimensions(
            flags.width,
            flags.height,
            flags.options.target_height,
        ) {
            Some((output_width, output_height)) if warp_device => {
                (output_width, output_height, None)
            }
            Some((output_width, output_height)) => match GpuScaler::new(
                &context.device,
                &context.device_context,
                flags.width,
                flags.height,
                output_width,
                output_height,
            ) {
                Ok(scaler) => (output_width, output_height, Some(scaler)),
                Err(error) => {
                    return Err(format!(
                        "The selected output resolution ({output_height}p) requires GPU downscaling, but the D3D11 video processor could not be initialized: {error}. No replay will be captured at a different resolution."
                    ));
                }
            },
            None => (flags.width, flags.height, None),
        };
        let mut options = flags.options;
        options.bitrate = automatic_bitrate(width, height, options.frame_rate);
        let gpu_nv12_converter = if warp_device {
            None
        } else {
            match GpuNv12Converter::new(
                &context.device,
                &context.device_context,
                width,
                height,
                options.frame_rate,
            ) {
                Ok(converter) => Some(converter),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        width,
                        height,
                        "The graphics card cannot convert colors; the processor does it"
                    );
                    None
                }
            }
        };
        let encoder_selection = if warp_device {
            EncoderSelection::SoftwareOnly
        } else {
            EncoderSelection::HardwarePreferred
        };
        let gpu_encoder = if flags.prefer_gpu_surface && !warp_device {
            start_gpu_surface_encoder(
                &context.device,
                &context.device_context,
                gpu_nv12_converter.as_ref(),
                width,
                height,
                &options,
            )
            .inspect_err(|error| {
                tracing::warn!(
                    %error,
                    "The encoder cannot read from the graphics card; using system memory"
                );
            })
            .ok()
        } else {
            None
        };
        let gpu_surface_requested = gpu_encoder.is_some();
        let (encoder, gpu_surfaces, gpu_pool_ledger) = match gpu_encoder {
            Some(gpu) => (gpu.encoder, Some(gpu.surfaces), Some(gpu.ledger)),
            None => (
                VideoEncoder::start_with_selection(
                    width,
                    height,
                    options.frame_rate,
                    options.bitrate,
                    options.gop_seconds(),
                    encoder_selection,
                )?,
                None,
                None,
            ),
        };
        let timeline_origin_100ns = {
            let mut buffer = flags.buffer.lock();
            buffer.start_recording();
            buffer.timeline_origin_100ns()
        };
        Ok(Self {
            stats: flags.stats,
            warp_device,
            session_started: Instant::now(),
            timeline_origin_100ns,
            source_cadence: SourceCadenceStats::default(),
            timestamp_smoother: SourceTimestampSmoother::default(),
            frame_pacer: CaptureFramePacer::default(),
            screen_outgrew_session: false,
            paced_frames_accepted: 0,
            paced_frames_dropped: 0,
            last_status_at: Instant::now(),
            last_status_encoder_accepted_frames: 0,
            last_status_encoder_output_samples: 0,
            encoder,
            readback: None,
            gpu_scaler,
            gpu_nv12_converter,
            gpu_nv12_enabled: false,
            gpu_nv12_path_logged: false,
            gpu_surface_requested,
            gpu_surface_enabled: false,
            gpu_surfaces,
            gpu_pool_ledger,
            idle: IdleRepeat::default(),
            options,
            width,
            height,
            buffer: flags.buffer,
            frames_dropped: 0,
            late_source_timestamp_drops: 0,
            gpu_surface_pool_empty_drops: 0,
            gpu_surface_replaced_frames: 0,
            encoder_submit_rejected_drops: 0,
            backend_transition_drops: 0,
            idle_repeat_frames_attempted: 0,
            idle_repeat_frames_deferred_backpressure: 0,
            readback_frames_dropped: 0,
            encoder_backend: "Initializing".to_owned(),
            encoder_backend_is_hardware: false,
            software_fallback_used: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        self.handle_screen_frame(frame)
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.finish_closed_session()
        })) {
            Ok(result) => result,
            Err(payload) => {
                let message = format!(
                    "Panic while finalizing a Windows Graphics Capture session: {}",
                    panic_payload_message(payload.as_ref())
                );
                tracing::error!(error = %message, "Closing the capture session panicked");
                Err(message)
            }
        }
    }
}

impl RollingBufferCapture {
    /// Processes one image. A panic ends the session, not clipzy.
    fn handle_screen_frame(&mut self, frame: &dyn ScreenFrame) -> Result<(), String> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.process_frame(frame))) {
            Ok(result) => result,
            Err(payload) => {
                let message = format!(
                    "Panic while processing a captured frame: {}",
                    panic_payload_message(payload.as_ref())
                );
                tracing::error!(error = %message, "Processing an image panicked; restarting capture");
                Err(message)
            }
        }
    }

    /// Breaks the encoder once, after `CLIPZY_TEST_FAIL_AFTER` frames.
    #[cfg(test)]
    fn fail_encoder_for_test(&mut self) -> Result<(), String> {
        use std::sync::atomic::AtomicBool;
        static FAILED: AtomicBool = AtomicBool::new(false);
        let threshold = std::env::var("CLIPZY_TEST_FAIL_AFTER")
            .ok()
            .and_then(|frames| frames.parse::<u64>().ok());
        if threshold.is_some_and(|threshold| self.paced_frames_accepted >= threshold)
            && self.gpu_surface_enabled
            && !FAILED.swap(true, Ordering::Relaxed)
            && !self.encoder.inject_runtime_failure_for_test()?
        {
            FAILED.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    fn process_frame(&mut self, frame: &dyn ScreenFrame) -> Result<(), String> {
        let callback_started = Instant::now();
        self.source_cadence.record_callback_start(callback_started);
        let frame_desc = frame.desc();
        let windows_timestamp_100ns = frame.timestamp_100ns()?;
        self.source_cadence
            .record(windows_timestamp_100ns, self.options.frame_rate);
        let frame_number = self.stats.frames_received.fetch_add(1, Ordering::Relaxed) + 1;
        self.idle
            .note_callback(callback_started, windows_timestamp_100ns);
        // From here on the frame uses its own position on the timeline, which
        // differs from the Windows timestamp only while timestamps repeat.
        let same_image = self
            .timestamp_smoother
            .repeats_previous(windows_timestamp_100ns)
            && frame.is_previous_image();
        let placed_timestamp_100ns = self.timestamp_smoother.place(
            windows_timestamp_100ns,
            self.options.frame_rate,
            same_image,
        );
        let source_timestamp_100ns = placed_timestamp_100ns.unwrap_or(windows_timestamp_100ns);

        // Fast screens deliver more images than the video needs. Drop them here,
        // before spending any work on them.
        let paced_frame_accepted = placed_timestamp_100ns.is_some_and(|timestamp| {
            self.frame_pacer
                .should_accept(timestamp, self.options.frame_rate)
        });
        self.source_cadence
            .record_pacer_decision(source_timestamp_100ns, paced_frame_accepted);
        if !paced_frame_accepted {
            self.paced_frames_dropped += 1;
            CaptureStats::record_duration(
                &self.stats.readback_callback_ns_total,
                &self.stats.readback_callback_ns_max,
                callback_started,
            );
            return Ok(());
        }
        self.paced_frames_accepted += 1;
        let frame_duration = 10_000_000_i64 / i64::from(self.options.frame_rate.max(1));

        let status_due = frame_number == 1
            || callback_started.saturating_duration_since(self.last_status_at)
                >= Duration::from_secs(5);
        if status_due {
            self.log_status(frame, frame_number, callback_started);
        }
        if frame_number == 1 {
            if self.warp_device {
                tracing::info!(
                    width = frame_desc.Width,
                    height = frame_desc.Height,
                    fps = self.options.frame_rate,
                    "First image, without a graphics card"
                );
            } else if self.gpu_surface_requested {
                tracing::info!(
                    width = frame_desc.Width,
                    height = frame_desc.Height,
                    fps = self.options.frame_rate,
                    "First image, read by the encoder from the graphics card"
                );
            } else {
                tracing::info!(
                    width = frame_desc.Width,
                    height = frame_desc.Height,
                    fps = self.options.frame_rate,
                    "First image, sent through system memory"
                );
            }
            self.stats.notify_first_frame();
        }

        if self.warp_device {
            let source_desc = &frame_desc;
            if source_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                return Err(format!(
                    "WARP CPU fallback expected BGRA8 WGC frames but received {:?}",
                    source_desc.Format
                ));
            }
            if source_desc.SampleDesc.Count != 1 || source_desc.SampleDesc.Quality != 0 {
                return Err(format!(
                    "WARP CPU readback requires a single-sample WGC texture (count {}, quality {})",
                    source_desc.SampleDesc.Count, source_desc.SampleDesc.Quality
                ));
            }
        }

        // A game may have changed the resolution.
        self.match_source_size(frame)?;

        if !self.send_to_gpu_encoder(frame, source_timestamp_100ns, frame_duration)? {
            self.send_through_memory(frame, frame_desc, source_timestamp_100ns, frame_duration)?;
        }
        CaptureStats::record_duration(
            &self.stats.readback_callback_ns_total,
            &self.stats.readback_callback_ns_max,
            callback_started,
        );
        Ok(())
    }

    /// Returns false if the image has to go through system memory.
    fn send_to_gpu_encoder(
        &mut self,
        frame: &dyn ScreenFrame,
        source_timestamp_100ns: i64,
        frame_duration: i64,
    ) -> Result<bool, String> {
        if !self.gpu_surface_requested || self.poll_encoder()? {
            return Ok(false);
        }
        if let Err(error) = self.submit_gpu_surface_frame(
            GpuFrameSource::Screen(frame.texture()),
            source_timestamp_100ns,
            frame_duration,
        ) {
            tracing::warn!(%error, "Could not send an image to the encoder");
            self.fallback_to_software(&error)?;
            return Ok(false);
        }
        #[cfg(test)]
        self.fail_encoder_for_test()?;
        if self.poll_encoder()? {
            self.backend_transition_drops += 1;
            self.frames_dropped += 1;
        }
        Ok(true)
    }

    /// Adapts the converter and the scaler when the screen images change size,
    /// for example because a game changed the resolution. The output size stays
    /// fixed because the encoder was configured for it.
    fn match_source_size(&mut self, frame: &dyn ScreenFrame) -> Result<(), String> {
        if self.warp_device {
            return Ok(());
        }
        let input = frame.desc();
        let input_size = (input.Width, input.Height);
        if let Some(converter) = self
            .gpu_nv12_converter
            .as_ref()
            .filter(|converter| !converter.accepts_input(input_size.0, input_size.1))
        {
            let replacement = converter.resized_input(
                input_size,
                self.gpu_surfaces.as_deref_mut().unwrap_or_default(),
            )?;
            self.gpu_nv12_converter = Some(replacement);
            tracing::info!(
                input_width = input_size.0,
                input_height = input_size.1,
                output_width = self.width,
                output_height = self.height,
                "The size of the screen images changed"
            );
        }
        // Without a scaler the images already had the output size.
        let scaler_matches = self
            .gpu_scaler
            .as_ref()
            .map_or(input_size == (self.width, self.height), |scaler| {
                scaler.accepts_input(input_size.0, input_size.1)
            });
        if !scaler_matches {
            self.gpu_scaler = Some(GpuScaler::new(
                frame.device(),
                frame.device_context(),
                input_size.0,
                input_size.1,
                self.width,
                self.height,
            )?);
        }
        Ok(())
    }

    fn finish_closed_session(&mut self) -> Result<(), String> {
        self.flush_pending_readbacks()?;
        self.stop_encoder()?;
        tracing::info!(
            frames = self.stats.frames_received.load(Ordering::Relaxed),
            frames_dropped = self.frames_dropped,
            readback_frames_dropped = self.readback_frames_dropped,
            "Capture session closed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;
