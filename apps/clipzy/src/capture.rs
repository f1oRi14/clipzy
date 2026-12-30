//! Turns screen images into the encoded video of the rolling replay.

mod border;
mod cadence;
mod engine;
mod readback;

use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use clipzy_core::{AppConfig, CircularBuffer};
use parking_lot::Mutex;
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_VIDEO_ENCODER, D3D11_CREATE_DEVICE_SINGLETHREADED,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_TEXTURE2D_DESC, ID3D11Device,
            ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
    core::Interface,
};
use windows_capture::{
    capture::{Context, GraphicsCaptureApiHandler},
    d3d11::{D3dDeviceType, SendDirectX},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
};

pub use border::{
    capture_border_can_be_hidden, has_package_identity, request_borderless_access,
    set_yellow_border_fix, wait_for_borderless_access,
};
use cadence::{
    CaptureFramePacer, IDLE_REPEAT_SAFETY_LAG_100NS, SourceCadenceStats, SourceTimestampSmoother,
    idle_repeat_submission_count, idle_repeat_target_timestamp_100ns, is_same_image,
    newly_deferred_repeat_count, repeat_schedule,
};
pub use engine::{CaptureEngineEvent, CapturePowerEvent, WindowsCaptureEngine};
use readback::{
    READBACK_RING_CAPACITY_HIGH_RES, ReadbackFrame, ReadbackPoll, ReusableStagingReadback,
    resize_bgra_bilinear,
};

use crate::{
    gpu_scaler::{
        GpuNv12Converter, GpuNv12PoolLedger, GpuNv12Surface, GpuScaler, scaled_output_dimensions,
    },
    gpu_timing::GpuStepTime,
    mft_encoder::{EncoderEvent, EncoderSelection, GpuEncoderSurfaceFrame, RawFrame, VideoEncoder},
    nv12_buffer::PooledNv12Buffer,
    screen_duplication::{ScreenDuplication, ScreenWaits},
};
const SEGMENT_DURATION_MS: u64 = 2_000;
// Extra video kept beyond the clip length. Saving waits for the encoder, and
// meanwhile the start of a full-length clip must not be dropped.
const REPLAY_FINALIZATION_HEADROOM_MS: u64 = 7_000;
/// Encoded video kept in RAM; older video goes to disk. A 30-second replay at
/// 1080p60 needs about 180 MiB, so it never touches the disk.
const NORMAL_MEMORY_BUDGET: u64 = 256 * 1024 * 1024;
const NORMAL_DISK_BUDGET: u64 = 2 * 1024 * 1024 * 1024;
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

/// WGC only delivers a frame when something on screen changes. After this much
/// silence the last frame is repeated at the configured frame rate so the
/// encoder timeline keeps moving and GOPs (which close by frame count) finish.
const IDLE_REPEAT_START_AFTER: Duration = Duration::from_millis(250);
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
/// Set to 0 to send frames to the encoder through system memory.
const GPU_SURFACE_ROUTE_OVERRIDE_ENV: &str = "CLIPZY_GPU_SURFACE";
fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_owned()
    } else {
        "non-string panic payload".to_owned()
    }
}

struct CaptureStats {
    frames_received: AtomicU64,
    readback_callback_ns_total: AtomicU64,
    readback_callback_ns_max: AtomicU64,
    readback_ready_age_ns_total: AtomicU64,
    readback_ready_age_ns_max: AtomicU64,
    gpu_copy_duration_ns_total: AtomicU64,
    gpu_copy_duration_ns_max: AtomicU64,
    gpu_copy_timing_samples: AtomicU64,
    gpu_copy_timing_invalid_samples: AtomicU64,
    readback_map_ns_total: AtomicU64,
    readback_map_ns_max: AtomicU64,
    readback_cpu_copy_ns_total: AtomicU64,
    readback_cpu_copy_ns_max: AtomicU64,
    readback_completed_frames: AtomicU64,
    readback_submitted_frames: AtomicU64,
    readback_ring_full_drops: AtomicU64,
    warp_cpu_map_copy_frames: AtomicU64,
    warp_cpu_map_copy_ns_total: AtomicU64,
    warp_cpu_map_copy_ns_max: AtomicU64,
    encoder_handoff_time_ns_total: AtomicU64,
    encoder_handoff_time_ns_max: AtomicU64,
    encoder_handoff_frames: AtomicU64,
    on_first_frame: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CaptureStats {
    fn record_duration(total: &AtomicU64, maximum: &AtomicU64, started: Instant) {
        let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        total.fetch_add(elapsed_ns, Ordering::Relaxed);
        maximum.fetch_max(elapsed_ns, Ordering::Relaxed);
    }

    fn average_ms(total: &AtomicU64, frames: u64) -> f64 {
        total.load(Ordering::Relaxed) as f64 / frames.max(1) as f64 / 1_000_000.0
    }

    fn maximum_ms(maximum: &AtomicU64) -> f64 {
        maximum.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }
}

/// Last frame handed to the encoder, kept (shared, not copied) so it can be
/// repeated while the screen is static.
struct RepeatableFrame {
    bgra: Option<Arc<Vec<u8>>>,
    nv12: Option<Arc<PooledNv12Buffer>>,
    /// With the GPU-surface encoder, pool slot of that frame. Its picture stays
    /// there until a newer frame takes the slot and becomes the last one.
    gpu_slot: Option<usize>,
    width: u32,
    height: u32,
    row_pitch: u32,
}

#[derive(Default)]
struct IdleRepeat {
    /// Last time WGC called back, accepted by the pacer or not.
    last_callback_at: Option<Instant>,
    /// Maps wall-clock time to the WGC source clock: the callback instant and
    /// the source timestamp of the frame delivered at it.
    anchor_instant: Option<Instant>,
    anchor_source_timestamp_100ns: i64,
    last_frame: Option<RepeatableFrame>,
    /// Source-clock timestamp of the last frame handed to the encoder (real or
    /// repeated). The encoder requires strictly increasing timestamps.
    last_submitted_source_timestamp_100ns: Option<i64>,
    /// Newest repeated image that the busy encoder made clipzy skip, so that it is
    /// counted once.
    last_backpressure_deferred_timestamp_100ns: Option<i64>,
    repeating: bool,
    repeated_in_streak: u64,
    late_frames_dropped: u64,
    disabled: bool,
}

impl IdleRepeat {
    fn note_callback(&mut self, at: Instant, source_timestamp_100ns: i64) {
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

impl CaptureStats {
    fn new(on_first_frame: impl FnOnce() + Send + 'static) -> Self {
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

    fn notify_first_frame(&self) {
        let callback = self.on_first_frame.lock().take();
        if let Some(callback) = callback {
            callback();
        }
    }
}

/// Runtime values taken from saved clipzy preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureOptions {
    pub retention_ms: u64,
    pub frame_rate: u32,
    /// Height of the encoded frame chosen by the user (480/720/1080). Monitors
    /// that are not taller than this are captured at their native size.
    pub target_height: u32,
    pub bitrate: u32,
    pub segment_duration_ms: u64,
    memory_budget_bytes: u64,
    disk_budget_bytes: u64,
}

/// Whether capture must restart to use `next`. Keep it in step with what
/// `CaptureOptions::from_config` reads: a restart loses the recorded replay.
pub fn capture_options_changed(previous: &AppConfig, next: &AppConfig) -> bool {
    CaptureOptions::from_config(previous) != CaptureOptions::from_config(next)
}

/// 40 Mbps at 1080p60, scaled by size and frame rate. The limits keep 480p sharp
/// and very wide screens reasonable.
fn automatic_bitrate(width: u32, height: u32, frame_rate: u32) -> u32 {
    const REFERENCE_WIDTH: u64 = 1_920;
    const REFERENCE_HEIGHT: u64 = 1_080;
    const REFERENCE_FPS: u64 = 60;
    const REFERENCE_BITRATE: u64 = 40_000_000;
    const MINIMUM_BITRATE: u64 = 2_500_000;
    const MAXIMUM_BITRATE: u64 = 50_000_000;

    let pixels = u64::from(width) * u64::from(height);
    let fps = u64::from(frame_rate.clamp(30, 60));
    let scaled =
        REFERENCE_BITRATE * pixels * fps / (REFERENCE_WIDTH * REFERENCE_HEIGHT * REFERENCE_FPS);

    scaled.clamp(MINIMUM_BITRATE, MAXIMUM_BITRATE) as u32
}

fn automatic_bitrate_for_height(target_height: u32, frame_rate: u32) -> u32 {
    // Config comparison has no monitor dimensions yet, so estimate 16:9.
    let target_width = (u64::from(target_height) * 16).div_ceil(9);
    automatic_bitrate(target_width as u32, target_height, frame_rate)
}

impl CaptureOptions {
    pub fn from_config(config: &AppConfig) -> Self {
        let frame_rate = u32::from(config.frame_rate.value());
        let target_height = config.resolution.height();
        let bitrate = automatic_bitrate_for_height(target_height, frame_rate);
        Self {
            retention_ms: u64::from(config.clip_seconds.clamp(5, 600)) * 1_000
                + REPLAY_FINALIZATION_HEADROOM_MS,
            frame_rate,
            target_height,
            bitrate,
            segment_duration_ms: SEGMENT_DURATION_MS,
            memory_budget_bytes: NORMAL_MEMORY_BUDGET,
            disk_budget_bytes: NORMAL_DISK_BUDGET,
        }
    }
}

/// One image of the screen, whichever Windows API delivered it.
trait ScreenFrame {
    /// Capture method, for the log.
    fn method(&self) -> &'static str;
    fn device(&self) -> &ID3D11Device;
    fn device_context(&self) -> &ID3D11DeviceContext;
    fn texture(&self) -> &ID3D11Texture2D;
    fn desc(&self) -> D3D11_TEXTURE2D_DESC;
    /// Performance counter time in 100 ns units, the clock audio uses too.
    fn timestamp_100ns(&self) -> Result<i64, String>;
    /// Whether this is the previous image with only the mouse pointer redrawn.
    /// Asked only when the timestamp repeats.
    fn is_previous_image(&self) -> bool;
    /// Images of this session that Windows replaced before they were read.
    fn missed_updates(&self) -> u64;
    /// Waits of the capture method itself, if it has any.
    fn waits(&self) -> ScreenWaits {
        ScreenWaits::default()
    }
    /// Work of the graphics card to copy each screen image, if clipzy does it.
    fn take_copy_gpu_time(&self) -> GpuStepTime {
        GpuStepTime::default()
    }
}

impl ScreenFrame for Frame<'_> {
    fn method(&self) -> &'static str {
        "Windows Graphics Capture"
    }

    fn device(&self) -> &ID3D11Device {
        self.device()
    }

    fn device_context(&self) -> &ID3D11DeviceContext {
        self.device_context()
    }

    fn texture(&self) -> &ID3D11Texture2D {
        self.as_raw_texture()
    }

    fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        *self.desc()
    }

    fn timestamp_100ns(&self) -> Result<i64, String> {
        self.timestamp()
            .map(|timestamp| timestamp.Duration)
            .map_err(|error| format!("Could not read WGC frame timestamp: {error}"))
    }

    fn is_previous_image(&self) -> bool {
        // Older Windows versions do not report changed regions; there every
        // repeated timestamp counts as a new image.
        self.dirty_regions().is_ok_and(|regions| {
            let areas = regions.iter().map(|region| {
                u64::try_from(region.width).unwrap_or(0) * u64::try_from(region.height).unwrap_or(0)
            });
            is_same_image(areas, self.width(), self.height())
        })
    }

    fn missed_updates(&self) -> u64 {
        0
    }
}

struct DuplicatedFrame<'a> {
    screen: &'a ScreenDuplication,
    timestamp_100ns: i64,
}

impl ScreenFrame for DuplicatedFrame<'_> {
    fn method(&self) -> &'static str {
        "Desktop Duplication"
    }

    fn device(&self) -> &ID3D11Device {
        self.screen.device()
    }

    fn device_context(&self) -> &ID3D11DeviceContext {
        self.screen.context()
    }

    fn texture(&self) -> &ID3D11Texture2D {
        self.screen.texture()
    }

    fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the output outlives the call.
        unsafe { self.screen.texture().GetDesc(&mut desc) };
        desc
    }

    fn timestamp_100ns(&self) -> Result<i64, String> {
        Ok(self.timestamp_100ns)
    }

    fn is_previous_image(&self) -> bool {
        // `ScreenDuplication` already leaves those out.
        false
    }

    fn missed_updates(&self) -> u64 {
        self.screen.missed_updates()
    }

    fn waits(&self) -> ScreenWaits {
        self.screen.waits()
    }

    fn take_copy_gpu_time(&self) -> GpuStepTime {
        self.screen.take_copy_gpu_time()
    }
}

/// Where the picture of a GPU-surface frame comes from.
#[derive(Clone, Copy)]
enum GpuFrameSource<'a> {
    /// Screen image of any size; it is scaled and converted in one GPU pass.
    Screen(&'a ID3D11Texture2D),
    /// Repeats the picture already converted into this pool slot.
    Slot(usize),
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
                            "The preferred GPU-surface capture route was not confirmed by the selected MFT; capture must transition to a compatible input route"
                                .to_owned(),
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
            (self.options.segment_duration_ms / 1_000).max(1) as u32,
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

    /// Converts one image and hands it to the encoder. Never waits: if every surface
    /// is busy an image is dropped. For a screen image that may be an older one still
    /// waiting, whichever leaves the smaller gap; a repeat never replaces a real one.
    fn submit_gpu_surface_frame(
        &mut self,
        source: GpuFrameSource<'_>,
        source_timestamp_100ns: i64,
        duration_100ns: i64,
    ) -> Result<bool, String> {
        if self
            .idle
            .last_submitted_source_timestamp_100ns
            .is_some_and(|last| source_timestamp_100ns <= last)
        {
            self.idle.late_frames_dropped += 1;
            self.late_source_timestamp_drops += 1;
            self.frames_dropped += 1;
            return Ok(false);
        }

        let ledger = self.gpu_pool_ledger.as_ref().ok_or_else(|| {
            "GPU-surface encoder is active without a pool ownership ledger".to_owned()
        })?;
        let (slot_index, replacement) = {
            let mut pool = ledger.lock();
            let free = pool.try_acquire();
            let replacement = if free.is_none() && matches!(source, GpuFrameSource::Screen(_)) {
                pool.try_replace_waiting(source_timestamp_100ns)
            } else {
                None
            };
            (free.or(replacement.map(|frame| frame.slot)), replacement)
        };
        if let Some(replacement) = replacement {
            self.encoder.note_replaced_gpu_surface();
            self.source_cadence
                .record_replaced_gap(replacement.remaining_gap_100ns);
            self.gpu_surface_replaced_frames += 1;
            self.frames_dropped += 1;
        }
        let Some(slot_index) = slot_index else {
            self.gpu_surface_pool_empty_drops += 1;
            self.frames_dropped += 1;
            return Ok(false);
        };

        let conversion_result = match (
            self.gpu_nv12_converter.as_ref(),
            self.gpu_surfaces
                .as_ref()
                .and_then(|surfaces| surfaces.get(slot_index)),
        ) {
            (Some(converter), Some(surface)) => match source {
                GpuFrameSource::Screen(texture) => converter.convert_into(texture, surface),
                // The picture is already there when its own slot comes round.
                GpuFrameSource::Slot(slot) if slot == slot_index => Ok(()),
                GpuFrameSource::Slot(slot) => self
                    .gpu_surfaces
                    .as_ref()
                    .and_then(|surfaces| surfaces.get(slot))
                    .map(|previous| converter.copy_surface(previous, surface))
                    .ok_or_else(|| format!("the repeated GPU surface {slot} does not exist")),
            },
            (None, _) => Err("GPU-surface encoder lost its BGRA-to-NV12 converter".to_owned()),
            (_, None) => Err(format!(
                "GPU-surface pool ledger acquired missing texture slot {slot_index}"
            )),
        };
        if let Err(error) = conversion_result {
            let _ = ledger.lock().quarantine(slot_index);
            return Err(format!(
                "Could not convert WGC frame into GPU pool slot {slot_index}: {error}"
            ));
        }
        if let Some(converter) = self.gpu_nv12_converter.as_ref() {
            converter.flush();
        }
        let ready_result = {
            let mut pool = ledger.lock();
            pool.mark_ready(slot_index, source_timestamp_100ns)
        };
        if let Err(error) = ready_result {
            let _ = ledger.lock().quarantine(slot_index);
            return Err(format!(
                "Could not mark GPU pool slot {slot_index} ready: {error}"
            ));
        }

        let origin = self.encoder_timeline_origin_candidate(source_timestamp_100ns);
        let encoder_timestamp_100ns = source_timestamp_100ns.saturating_sub(origin).max(0);
        let texture = self
            .gpu_surfaces
            .as_ref()
            .and_then(|surfaces| surfaces.get(slot_index))
            .ok_or_else(|| {
                let _ = ledger.lock().quarantine(slot_index);
                format!("GPU pool lost texture slot {slot_index} after conversion")
            })?
            .texture()
            .clone();
        let submission = GpuEncoderSurfaceFrame {
            slot_index,
            source_timestamp_100ns,
            encoder_timestamp_100ns,
            duration_100ns,
            texture: SendDirectX::new(texture),
        };
        let handoff_started = Instant::now();
        let submit_result = self.encoder.submit_gpu_surface(submission);
        CaptureStats::record_duration(
            &self.stats.encoder_handoff_time_ns_total,
            &self.stats.encoder_handoff_time_ns_max,
            handoff_started,
        );
        self.stats
            .encoder_handoff_frames
            .fetch_add(1, Ordering::Relaxed);

        match submit_result {
            Ok(true) => {
                self.commit_encoder_timeline_origin(source_timestamp_100ns);
                self.idle.last_submitted_source_timestamp_100ns = Some(source_timestamp_100ns);
                self.source_cadence.record_submitted(source_timestamp_100ns);
                self.idle.last_frame = Some(RepeatableFrame {
                    bgra: None,
                    nv12: None,
                    gpu_slot: Some(slot_index),
                    width: self.width,
                    height: self.height,
                    row_pitch: 0,
                });
                Ok(true)
            }
            Ok(false) => {
                let cancel_result = {
                    let mut pool = ledger.lock();
                    pool.cancel_ready_submission(slot_index, source_timestamp_100ns)
                };
                if let Err(error) = cancel_result {
                    let _ = ledger.lock().quarantine(slot_index);
                    return Err(format!(
                        "GPU encoder queue rejected slot {slot_index}, but it could not be safely returned to the pool and was quarantined: {error}"
                    ));
                }
                self.encoder_submit_rejected_drops += 1;
                self.frames_dropped += 1;
                Ok(false)
            }
            Err(error) => {
                ledger.lock().quarantine_busy_slots();
                Err(format!(
                    "GPU-surface encoder disconnected during frame handoff: {error}"
                ))
            }
        }
    }

    fn prepare_completed_readback_frame(
        &self,
        mut frame: ReadbackFrame,
    ) -> Result<ReadbackFrame, String> {
        if !self.warp_device || (frame.width == self.width && frame.height == self.height) {
            return Ok(frame);
        }
        let bgra = frame.bgra.as_ref().ok_or_else(|| {
            "WARP CPU scaling received a completed frame without BGRA pixels".to_owned()
        })?;
        let (scaled, row_pitch) = resize_bgra_bilinear(
            bgra,
            frame.row_pitch,
            frame.width,
            frame.height,
            self.width,
            self.height,
        )?;
        frame.width = self.width;
        frame.height = self.height;
        frame.row_pitch = row_pitch;
        frame.bgra = Some(Arc::new(scaled));
        Ok(frame)
    }

    fn submit_readback_frame(&mut self, frame: ReadbackFrame) -> Result<bool, String> {
        // The encoder needs strictly increasing timestamps. A real frame can
        // only be older than the last submitted one if repeated frames already
        // covered its slot, so it is dropped instead of being sent out of order.
        if self
            .idle
            .last_submitted_source_timestamp_100ns
            .is_some_and(|last| frame.source_timestamp_100ns <= last)
        {
            self.idle.late_frames_dropped += 1;
            self.late_source_timestamp_drops += 1;
            self.frames_dropped += 1;
            return Ok(false);
        }
        let repeatable_frame = RepeatableFrame {
            bgra: frame.bgra.as_ref().map(Arc::clone),
            nv12: frame.nv12.as_ref().map(Arc::clone),
            gpu_slot: None,
            width: frame.width,
            height: frame.height,
            row_pitch: frame.row_pitch,
        };
        let origin = self.encoder_timeline_origin_candidate(frame.source_timestamp_100ns);
        let elapsed_100ns = frame.source_timestamp_100ns.saturating_sub(origin).max(0);
        let handoff_started = Instant::now();
        let submit_result = self.encoder.submit(RawFrame {
            timestamp_100ns: elapsed_100ns,
            duration_100ns: frame.duration_100ns,
            width: frame.width,
            height: frame.height,
            row_pitch: frame.row_pitch,
            bgra: frame.bgra.unwrap_or_else(|| Arc::new(Vec::new())),
            nv12: frame.nv12,
        });
        CaptureStats::record_duration(
            &self.stats.encoder_handoff_time_ns_total,
            &self.stats.encoder_handoff_time_ns_max,
            handoff_started,
        );
        self.stats
            .encoder_handoff_frames
            .fetch_add(1, Ordering::Relaxed);

        let accepted = match submit_result {
            Ok(accepted) => accepted,
            Err(error) => {
                // If the encoder has just failed, its last event says why.
                if self.poll_encoder()? {
                    self.backend_transition_drops += 1;
                    self.frames_dropped += 1;
                    return Ok(true);
                }
                if self.encoder_backend_is_hardware {
                    self.fallback_to_software(&error)?;
                    return Ok(true);
                }
                return Err(error);
            }
        };
        if !accepted {
            self.encoder_submit_rejected_drops += 1;
            self.frames_dropped += 1;
        } else {
            self.commit_encoder_timeline_origin(frame.source_timestamp_100ns);
            self.idle.last_submitted_source_timestamp_100ns = Some(frame.source_timestamp_100ns);
            self.source_cadence
                .record_submitted(frame.source_timestamp_100ns);
            if self
                .idle
                .last_backpressure_deferred_timestamp_100ns
                .is_some_and(|last_deferred| frame.source_timestamp_100ns >= last_deferred)
            {
                self.idle.last_backpressure_deferred_timestamp_100ns = None;
            }
            self.idle.last_frame = Some(repeatable_frame);
        }

        if self.poll_encoder()? {
            self.backend_transition_drops += 1;
            self.frames_dropped += 1;
            return Ok(true);
        }
        Ok(false)
    }

    fn flush_pending_readbacks(&mut self) -> Result<(), String> {
        if let Some(readback) = self.readback.as_ref() {
            readback.flush();
        } else {
            return Ok(());
        }

        // Shutdown is allowed a short bounded drain. This wait is outside the
        // live frame path and prevents the final few frames from being omitted.
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let poll_result = self
                .readback
                .as_mut()
                .map(|readback| readback.poll_completed(&self.stats))
                .transpose()?;
            match poll_result {
                Some(ReadbackPoll::Frame(frame)) => {
                    let frame = self.prepare_completed_readback_frame(frame)?;
                    let _ = self.submit_readback_frame(frame)?;
                }
                Some(ReadbackPoll::Discarded) => {}
                Some(ReadbackPoll::NotReady) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                None => break,
            }
            if self
                .readback
                .as_ref()
                .is_none_or(|readback| readback.pending_len() == 0)
            {
                break;
            }
        }

        if let Some(readback) = self.readback.as_mut() {
            let remaining = readback.pending_len();
            if remaining > 0 {
                self.readback_frames_dropped += readback.discard_pending_frames();
                readback.flush();
                tracing::warn!(
                    remaining,
                    "Some images were still being copied when the session ended"
                );
            }
        }
        Ok(())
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
        let mut gpu_surface_requested = false;
        let mut gpu_surfaces = None;
        let mut gpu_pool_ledger = None;
        let encoder_selection = if warp_device {
            EncoderSelection::SoftwareOnly
        } else {
            EncoderSelection::HardwarePreferred
        };
        let encoder = if flags.prefer_gpu_surface && !warp_device {
            let gpu_setup = (|| -> Result<
                (
                    VideoEncoder,
                    Vec<GpuNv12Surface>,
                    Arc<Mutex<GpuNv12PoolLedger>>,
                ),
                String,
            > {
                if !d3d11_video_support {
                    return Err(
                        "The live WGC D3D11 device was not created with VIDEO_SUPPORT".to_owned(),
                    );
                }
                if device_creation_flags & D3D11_CREATE_DEVICE_SINGLETHREADED.0 != 0 {
                    return Err(
                        "The live WGC D3D11 device was created with SINGLETHREADED and cannot be shared by the capture and MFT workers".to_owned(),
                    );
                }
                let converter = gpu_nv12_converter.as_ref().ok_or_else(|| {
                    "The WGC device could not initialize the BGRA-to-NV12 video processor".to_owned()
                })?;

                // Capture, the supervisor and Media Foundation use this device from
                // different threads.
                let multithread: ID3D11Multithread = context
                    .device_context
                    .cast()
                    .map_err(|error| {
                        format!(
                            "The live WGC immediate context does not expose ID3D11Multithread: {error}"
                        )
                    })?;
                let was_multithread_protected = unsafe {
                    multithread.SetMultithreadProtected(true).as_bool()
                };
                if !unsafe { multithread.GetMultithreadProtected().as_bool() } {
                    return Err(
                        "Could not enable D3D11 immediate-context multithread protection".to_owned(),
                    );
                }

                let pool_capacity = gpu_surface_pool_capacity(width, height);
                let mut surfaces = Vec::with_capacity(pool_capacity);
                for index in 0..pool_capacity {
                    surfaces.push(
                        converter
                            .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                            .map_err(|error| {
                                format!(
                                    "Could not allocate GPU surface {} of {}: {error}",
                                    index + 1,
                                    pool_capacity
                                )
                            })?,
                    );
                }
                let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(
                    pool_capacity,
                )?));
                let encoder = VideoEncoder::start_gpu_surface_hardware_only(
                    width,
                    height,
                    options.frame_rate,
                    options.bitrate,
                    (options.segment_duration_ms / 1_000).max(1) as u32,
                    SendDirectX::new(context.device.clone()),
                    Arc::clone(&ledger),
                    pool_capacity,
                )?;
                tracing::info!(
                    pool_capacity,
                    previous_multithread_protection = was_multithread_protected,
                    "The encoder reads images directly from the graphics card"
                );
                Ok((encoder, surfaces, ledger))
            })();

            match gpu_setup {
                Ok((encoder, surfaces, ledger)) => {
                    gpu_surface_requested = true;
                    gpu_surfaces = Some(surfaces);
                    gpu_pool_ledger = Some(ledger);
                    encoder
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "The encoder cannot read from the graphics card; using system memory"
                    );
                    VideoEncoder::start_with_selection(
                        width,
                        height,
                        options.frame_rate,
                        options.bitrate,
                        (options.segment_duration_ms / 1_000).max(1) as u32,
                        encoder_selection,
                    )?
                }
            }
        } else {
            VideoEncoder::start_with_selection(
                width,
                height,
                options.frame_rate,
                options.bitrate,
                (options.segment_duration_ms / 1_000).max(1) as u32,
                encoder_selection,
            )?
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
        let width = frame_desc.Width & !1;
        let height = frame_desc.Height & !1;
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

        let heartbeat_due = frame_number == 1
            || callback_started.saturating_duration_since(self.last_status_at)
                >= Duration::from_secs(5);
        if heartbeat_due {
            let heartbeat_elapsed_seconds = callback_started
                .saturating_duration_since(self.last_status_at)
                .as_secs_f64()
                .max(0.001);
            self.last_status_at = callback_started;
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
        if frame_number == 1 {
            if self.warp_device {
                tracing::info!(
                    width,
                    height,
                    fps = self.options.frame_rate,
                    "WGC delivered the first frame to the bounded asynchronous WARP readback and software H.264 path"
                );
            } else if self.gpu_surface_requested {
                tracing::info!(
                    width,
                    height,
                    fps = self.options.frame_rate,
                    "WGC delivered the first frame to the GPU-surface replay encoder"
                );
            } else {
                tracing::info!(
                    width,
                    height,
                    fps = self.options.frame_rate,
                    "WGC delivered the first frame to the asynchronous D3D11 readback ring"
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

        // The GPU-surface route bypasses staging readback entirely:
        // one GPU pass takes the screen image to the encoder's own surface.
        if self.gpu_surface_requested && !self.poll_encoder()? {
            match self.submit_gpu_surface_frame(
                GpuFrameSource::Screen(frame.texture()),
                source_timestamp_100ns,
                frame_duration,
            ) {
                Ok(_) => {
                    #[cfg(test)]
                    self.fail_encoder_for_test()?;
                    if self.poll_encoder()? {
                        self.backend_transition_drops += 1;
                        self.frames_dropped += 1;
                    }
                    CaptureStats::record_duration(
                        &self.stats.readback_callback_ns_total,
                        &self.stats.readback_callback_ns_max,
                        callback_started,
                    );
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Could not send an image to the encoder"
                    );
                    self.fallback_to_software(&error)?;
                }
            }
        }
        let wants_gpu_nv12 = self.gpu_nv12_enabled && self.gpu_nv12_converter.is_some();
        let bgra_source_desc = match self.gpu_scaler.as_ref() {
            Some(scaler) => scaler.output_desc(),
            None => frame_desc,
        };
        let source_desc = if wants_gpu_nv12 {
            self.gpu_nv12_converter
                .as_ref()
                .map(GpuNv12Converter::output_desc)
                .unwrap_or(bgra_source_desc)
        } else {
            bgra_source_desc
        };
        if self
            .readback
            .as_ref()
            .is_none_or(|readback| !readback.matches(&source_desc))
        {
            if let Some(old_readback) = self.readback.as_mut() {
                self.readback_frames_dropped += old_readback.discard_pending_frames();
                old_readback.flush();
            }
            let readback = match ReusableStagingReadback::new(
                frame.device(),
                frame.device_context(),
                &source_desc,
                self.warp_device,
            ) {
                Ok(readback) => readback,
                Err(error) if wants_gpu_nv12 => {
                    tracing::warn!(
                        %error,
                        "Could not copy converted images; the processor converts the colors"
                    );
                    self.gpu_nv12_enabled = false;
                    self.gpu_nv12_converter = None;
                    ReusableStagingReadback::new(
                        frame.device(),
                        frame.device_context(),
                        &bgra_source_desc,
                        self.warp_device,
                    )?
                }
                Err(error) => return Err(error),
            };
            self.readback = Some(readback);
        }

        // Materialize only completed copies. The current frame is queued for a
        // future callback, avoiding a same-frame CopyResource -> blocking Map.
        let mut completed_frames = Vec::with_capacity(self.readback.as_ref().map_or(
            READBACK_RING_CAPACITY_HIGH_RES,
            ReusableStagingReadback::capacity,
        ));
        loop {
            let readback = self.readback.as_mut().ok_or_else(|| {
                "D3D11 readback ring was unexpectedly unavailable while polling frames".to_owned()
            })?;
            let result = readback.poll_completed(&self.stats)?;
            match result {
                ReadbackPoll::Frame(completed) => completed_frames.push(completed),
                ReadbackPoll::Discarded => {}
                ReadbackPoll::NotReady => break,
            }
        }

        let readback_has_free_slot = self
            .readback
            .as_ref()
            .is_some_and(ReusableStagingReadback::has_free_slot);
        // NV12 conversion also scales; only a BGRA readback needs the scaler.
        let readback_source = if !readback_has_free_slot {
            None
        } else if let Some(scaler) = self.gpu_scaler.as_ref().filter(|_| !wants_gpu_nv12) {
            scaler.scale(frame.texture())?;
            Some(scaler.output_texture().clone())
        } else {
            Some(frame.texture().clone())
        };
        let mut disable_gpu_nv12 = false;
        let mut gpu_nv12_frame_converted = false;
        let enqueued = {
            let readback = self.readback.as_mut().ok_or_else(|| {
                "D3D11 readback ring was unexpectedly unavailable while queueing a frame".to_owned()
            })?;
            if readback.has_free_slot() {
                let source = readback_source.as_ref().ok_or_else(|| {
                    "A free D3D11 readback slot has no current source texture".to_owned()
                })?;
                if self.gpu_nv12_enabled {
                    if let Some(converter) = self.gpu_nv12_converter.as_ref() {
                        match converter.convert(source) {
                            Ok(()) => {
                                gpu_nv12_frame_converted = true;
                                readback.enqueue_copy(
                                    converter.output_texture(),
                                    source_timestamp_100ns,
                                    frame_duration,
                                )?
                            }
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "The graphics card failed to convert an image; the processor converts the colors"
                                );
                                disable_gpu_nv12 = true;
                                false
                            }
                        }
                    } else {
                        readback.enqueue_copy(source, source_timestamp_100ns, frame_duration)?
                    }
                } else {
                    readback.enqueue_copy(source, source_timestamp_100ns, frame_duration)?
                }
            } else {
                false
            }
        };
        if disable_gpu_nv12 {
            self.gpu_nv12_enabled = false;
            self.gpu_nv12_converter = None;
        }
        if gpu_nv12_frame_converted && !self.gpu_nv12_path_logged {
            self.gpu_nv12_path_logged = true;
            tracing::info!(
                width = self.width,
                height = self.height,
                "The graphics card converts the colors"
            );
        }
        if enqueued {
            self.stats
                .readback_submitted_frames
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.stats
                .readback_ring_full_drops
                .fetch_add(1, Ordering::Relaxed);
            self.readback_frames_dropped += 1;
        }
        let mut completed_frames = completed_frames.into_iter();
        while let Some(completed) = completed_frames.next() {
            let completed = self.prepare_completed_readback_frame(completed)?;
            let fallback_performed = self.submit_readback_frame(completed)?;
            if fallback_performed {
                self.readback_frames_dropped += completed_frames.count() as u64;
                break;
            }
        }
        CaptureStats::record_duration(
            &self.stats.readback_callback_ns_total,
            &self.stats.readback_callback_ns_max,
            callback_started,
        );

        Ok(())
    }

    /// Polls finished readbacks without queueing a new frame and hands them to
    /// the encoder in order.
    fn drain_completed_readbacks(&mut self) -> Result<(), String> {
        let Some(readback) = self.readback.as_mut() else {
            return Ok(());
        };
        let mut completed_frames = Vec::new();
        loop {
            match readback.poll_completed(&self.stats)? {
                ReadbackPoll::Frame(completed) => completed_frames.push(completed),
                ReadbackPoll::Discarded => {}
                ReadbackPoll::NotReady => break,
            }
        }
        let mut completed_frames = completed_frames.into_iter();
        while let Some(completed) = completed_frames.next() {
            let completed = self.prepare_completed_readback_frame(completed)?;
            let fallback_performed = self.submit_readback_frame(completed)?;
            if fallback_performed {
                self.readback_frames_dropped += completed_frames.count() as u64;
                break;
            }
        }
        Ok(())
    }

    /// Windows sends an image only when the screen changes. On a still screen this
    /// delivers the images still being copied and then repeats the last one, so that
    /// the encoder keeps going and a clip can always be saved.
    fn idle_tick(&mut self, now: Instant) -> Result<(), String> {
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
mod tests {
    use super::*;
    use clipzy_core::{FrameRate, Resolution};

    #[test]
    fn gpu_surface_pool_covers_an_idle_burst_and_stays_bounded_at_4k() {
        assert_eq!(super::gpu_surface_pool_capacity(1920, 1080), 12);
        assert_eq!(super::gpu_surface_pool_capacity(2560, 1440), 8);
        assert!(super::gpu_surface_pool_capacity(2560, 1440) >= cadence::IDLE_REPEAT_MAX_BURST);
        assert_eq!(super::gpu_surface_pool_capacity(3840, 2160), 4);
    }

    #[test]
    fn gpu_surface_route_is_preferred_by_default_and_can_be_overridden() {
        assert!(gpu_surface_capture_preferred_from_env(None));
        for value in ["1", "true", "TRUE", "yes", "on", " On ", "auto", "prefer"] {
            assert!(
                gpu_surface_capture_preferred_from_env(Some(value)),
                "expected {value:?} to prefer the GPU-surface route"
            );
        }
        for value in ["", "0", "false", "no", "off", "enabled", "  "] {
            assert!(
                !gpu_surface_capture_preferred_from_env(Some(value)),
                "expected {value:?} to force the system-memory/readback route"
            );
        }
    }

    #[test]
    fn hotkey_and_save_destination_changes_do_not_restart_capture() {
        let previous = AppConfig::default();
        let mut next = previous.clone();
        next.hotkey = "F9".to_owned();
        next.save_directory = std::path::PathBuf::from("C:\\clips");
        next.system_audio_volume_percent = 75;
        next.microphone_volume_percent = 80;

        assert!(!capture_options_changed(&previous, &next));
    }

    #[test]
    fn capture_retention_includes_final_gop_headroom() {
        let config = AppConfig::default();
        let options = CaptureOptions::from_config(&config);
        assert_eq!(
            options.retention_ms,
            u64::from(config.clip_seconds) * 1_000 + REPLAY_FINALIZATION_HEADROOM_MS
        );
    }

    #[test]
    fn replay_duration_changes_restart_capture_retention() {
        let previous = AppConfig::default();
        let mut next = previous.clone();
        next.clip_seconds = previous.clip_seconds - 5;

        assert!(capture_options_changed(&previous, &next));
    }

    #[test]
    fn frame_rate_and_resolution_changes_restart_capture() {
        let previous = AppConfig::default();
        let mut next = previous.clone();
        next.frame_rate = FrameRate::Fps30;
        assert!(capture_options_changed(&previous, &next));

        let mut next = previous.clone();
        next.resolution = Resolution::P720;
        assert!(capture_options_changed(&previous, &next));
    }

    #[test]
    fn default_replay_fits_in_memory_without_spilling_to_disk() {
        let options = CaptureOptions::from_config(&AppConfig {
            clip_seconds: 30,
            resolution: clipzy_core::Resolution::P1080,
            frame_rate: clipzy_core::FrameRate::Fps60,
            ..AppConfig::default()
        });
        let expected_bytes = u64::from(options.bitrate) / 8 * options.retention_ms / 1_000;
        // Leave room for encoder overshoot and the GOP being evicted.
        assert!(expected_bytes * 5 / 4 < options.memory_budget_bytes);
    }

    #[test]
    fn automatic_bitrate_scales_with_resolution_and_frame_rate() {
        assert_eq!(automatic_bitrate(1_920, 1_080, 60), 40_000_000);
        assert_eq!(automatic_bitrate(1_280, 720, 60), 17_777_777);
        assert_eq!(automatic_bitrate(854, 480, 60), 7_907_407);
        assert_eq!(automatic_bitrate(1_920, 1_080, 30), 20_000_000);
        assert_eq!(automatic_bitrate(854, 480, 30), 3_953_703);
        assert_eq!(automatic_bitrate(2_560, 1_080, 60), 50_000_000);
        assert_eq!(automatic_bitrate(3_840, 2_160, 60), 50_000_000);
        assert_eq!(automatic_bitrate_for_height(1_080, 60), 40_000_000);
    }

    #[test]
    fn resolution_changes_restart_capture() {
        let previous = AppConfig::default();
        let mut next = previous.clone();
        next.resolution = Resolution::P720;

        assert!(capture_options_changed(&previous, &next));
    }

    #[test]
    fn capture_options_follow_the_selected_resolution_height() {
        let mut config = AppConfig::default();
        for (resolution, height) in [
            (Resolution::P480, 480),
            (Resolution::P720, 720),
            (Resolution::P1080, 1080),
        ] {
            config.resolution = resolution;
            assert_eq!(CaptureOptions::from_config(&config).target_height, height);
        }
    }
}
