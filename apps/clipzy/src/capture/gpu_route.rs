//! Images that go from the screen to the encoder without leaving the graphics card.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

use parking_lot::Mutex;
use windows::{
    Win32::Graphics::Direct3D11::{
        D3D11_BIND_VIDEO_ENCODER, D3D11_CREATE_DEVICE_SINGLETHREADED,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
        ID3D11Texture2D,
    },
    core::Interface,
};
use windows_capture::d3d11::SendDirectX;

use super::{
    CaptureOptions, CaptureStats, RollingBufferCapture, gpu_surface_pool_capacity,
    idle::RepeatableFrame,
};
use crate::{
    gpu_scaler::{GpuNv12Converter, GpuNv12PoolLedger, GpuNv12Surface},
    mft_encoder::{GpuEncoderSurfaceFrame, VideoEncoder},
};

/// Where the picture of a GPU-surface frame comes from.
#[derive(Clone, Copy)]
pub(super) enum GpuFrameSource<'a> {
    /// Screen image of any size; it is scaled and converted in one GPU pass.
    Screen(&'a ID3D11Texture2D),
    /// Repeats the picture already converted into this pool slot.
    Slot(usize),
}

pub(super) struct GpuSurfaceEncoder {
    pub(super) encoder: VideoEncoder,
    pub(super) surfaces: Vec<GpuNv12Surface>,
    pub(super) ledger: Arc<Mutex<GpuNv12PoolLedger>>,
}

/// Starts an encoder that reads the surfaces of `converter`.
pub(super) fn start_gpu_surface_encoder(
    device: &ID3D11Device,
    device_context: &ID3D11DeviceContext,
    converter: Option<&GpuNv12Converter>,
    width: u32,
    height: u32,
    options: &CaptureOptions,
) -> Result<GpuSurfaceEncoder, String> {
    let creation_flags = unsafe { device.GetCreationFlags() };
    if creation_flags & D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 == 0 {
        return Err("The Direct3D device does not support video".to_owned());
    }
    if creation_flags & D3D11_CREATE_DEVICE_SINGLETHREADED.0 != 0 {
        return Err("The Direct3D device cannot be used from several threads".to_owned());
    }
    let converter = converter.ok_or("The graphics card cannot convert colors")?;

    // Capture, the supervisor and Media Foundation use this device from
    // different threads.
    let multithread: ID3D11Multithread = device_context
        .cast()
        .map_err(|error| format!("The Direct3D device has no thread protection: {error}"))?;
    let was_multithread_protected = unsafe { multithread.SetMultithreadProtected(true).as_bool() };
    if !unsafe { multithread.GetMultithreadProtected().as_bool() } {
        return Err("Could not turn on the thread protection of Direct3D".to_owned());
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
    let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(pool_capacity)?));
    let encoder = VideoEncoder::start_gpu_surface_hardware_only(
        width,
        height,
        options.frame_rate,
        options.bitrate,
        options.gop_seconds(),
        SendDirectX::new(device.clone()),
        Arc::clone(&ledger),
        pool_capacity,
    )?;
    tracing::info!(
        pool_capacity,
        previous_multithread_protection = was_multithread_protected,
        "The encoder reads images directly from the graphics card"
    );
    Ok(GpuSurfaceEncoder {
        encoder,
        surfaces,
        ledger,
    })
}

impl RollingBufferCapture {
    /// Converts one image and hands it to the encoder. Never waits: if every surface
    /// is busy an image is dropped. For a screen image that may be an older one still
    /// waiting, whichever leaves the smaller gap; a repeat never replaces a real one.
    pub(super) fn submit_gpu_surface_frame(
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
}
