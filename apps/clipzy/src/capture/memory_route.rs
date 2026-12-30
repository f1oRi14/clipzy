//! Images that reach the encoder through system memory.

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC;

use super::{
    CaptureStats, RollingBufferCapture,
    idle::RepeatableFrame,
    readback::{ReadbackFrame, ReadbackPoll, ReusableStagingReadback, resize_bgra_bilinear},
    source::ScreenFrame,
};
use crate::{gpu_scaler::GpuNv12Converter, mft_encoder::RawFrame};

impl RollingBufferCapture {
    /// Starts copying one image and sends the encoder those already copied.
    pub(super) fn send_through_memory(
        &mut self,
        frame: &dyn ScreenFrame,
        frame_desc: D3D11_TEXTURE2D_DESC,
        source_timestamp_100ns: i64,
        frame_duration: i64,
    ) -> Result<(), String> {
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

        // The current image is collected in a later call, so nothing waits for its copy.
        let completed_frames = self.take_completed_readbacks()?;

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
        let mut conversion_failed = false;
        let mut gpu_nv12_frame_converted = false;
        let mut enqueued = false;
        if let (Some(source), Some(readback)) = (readback_source.as_ref(), self.readback.as_mut()) {
            let converter = self
                .gpu_nv12_converter
                .as_ref()
                .filter(|_| self.gpu_nv12_enabled);
            let image = match converter.map(|converter| (converter, converter.convert(source))) {
                None => Some(source),
                Some((converter, Ok(()))) => {
                    gpu_nv12_frame_converted = true;
                    Some(converter.output_texture())
                }
                Some((_, Err(error))) => {
                    tracing::warn!(
                        %error,
                        "The graphics card failed to convert an image; the processor converts the colors"
                    );
                    conversion_failed = true;
                    None
                }
            };
            if let Some(image) = image {
                enqueued = readback.enqueue_copy(image, source_timestamp_100ns, frame_duration)?;
            }
        }
        if conversion_failed {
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
        self.submit_completed_readbacks(completed_frames)
    }

    fn take_completed_readbacks(&mut self) -> Result<Vec<ReadbackFrame>, String> {
        let mut completed_frames = Vec::new();
        if let Some(readback) = self.readback.as_mut() {
            loop {
                match readback.poll_completed(&self.stats)? {
                    ReadbackPoll::Frame(completed) => completed_frames.push(completed),
                    ReadbackPoll::Discarded => {}
                    ReadbackPoll::NotReady => break,
                }
            }
        }
        Ok(completed_frames)
    }

    fn submit_completed_readbacks(&mut self, frames: Vec<ReadbackFrame>) -> Result<(), String> {
        let mut frames = frames.into_iter();
        while let Some(completed) = frames.next() {
            let completed = self.prepare_completed_readback_frame(completed)?;
            let fallback_performed = self.submit_readback_frame(completed)?;
            if fallback_performed {
                self.readback_frames_dropped += frames.count() as u64;
                break;
            }
        }
        Ok(())
    }

    /// Sends the encoder the images already copied, without copying a new one.
    pub(super) fn drain_completed_readbacks(&mut self) -> Result<(), String> {
        let completed_frames = self.take_completed_readbacks()?;
        self.submit_completed_readbacks(completed_frames)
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

    pub(super) fn submit_readback_frame(&mut self, frame: ReadbackFrame) -> Result<bool, String> {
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

    pub(super) fn flush_pending_readbacks(&mut self) -> Result<(), String> {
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
}
