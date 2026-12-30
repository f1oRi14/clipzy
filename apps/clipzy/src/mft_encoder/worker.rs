//! The thread that feeds the encoder and collects the video.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
};
use windows_capture::d3d11::SendDirectX;

use super::discovery::{HardwareVendor, discover_h264_encoder_candidates};
use super::gop::GopAccumulator;
use super::hardware::{
    AsyncMftH264Encoder, EncoderSignal, HELD_SAMPLES_TIMEOUT, HardwareInputFormat,
    HeldSampleRelease, PendingGpuPoolInput,
};
use super::samples::{
    ReusableMftInputSample, bgra_to_nv12_into, create_gpu_nv12_input_sample_from_texture,
    create_nv12_input_sample_from_bgra, create_rgb32_input_sample,
    mft_allows_reusable_input_sample, nv12_output_size,
};
use super::software::MftH264Encoder;
use super::telemetry::EncoderTelemetry;
use super::{EncoderCommand, EncoderEvent, EncoderSelection, MF_E_NOTACCEPTING_HR, MfRuntime};
use crate::encoded_segment::H264Sample;
use crate::gpu_scaler::GpuNv12PoolLedger;
use crate::thread_priority::{HardwareEncoderPriority, RealtimeTask, RealtimeThread};

/// If the encoder fails, the surfaces it was using must not be reused.
pub(super) struct GpuPoolFailureQuarantineGuard {
    ledger: Arc<Mutex<GpuNv12PoolLedger>>,
    armed: bool,
}

impl GpuPoolFailureQuarantineGuard {
    pub(super) fn new(ledger: Arc<Mutex<GpuNv12PoolLedger>>) -> Self {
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

pub(super) fn encoder_worker(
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
                        let samples = encoder.drain_output()?;
                        record_software_output_batch(&telemetry, output_started, &samples);
                        for sample in samples {
                            if let Some((start_ms, duration_ms, payload)) = gops.push(sample)? {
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
                let samples = encoder.drain_output()?;
                record_software_output_batch(&telemetry, output_started, &samples);
                for sample in samples {
                    if let Some((start_ms, duration_ms, payload)) = gops.push(sample)? {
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
                let samples = encoder.drain_output()?;
                record_software_output_batch(&telemetry, output_started, &samples);
                for sample in samples {
                    if let Some((start_ms, duration_ms, payload)) = gops.push(sample)? {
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
    samples: &[H264Sample],
) {
    let byte_count = samples.iter().map(|sample| sample.data.len() as u64).sum();
    telemetry.record_output_process(started, samples.len() as u64, byte_count);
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
pub(super) fn encoder_worker_gpu_surface(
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
pub(super) fn reconcile_hardware_output_timestamp(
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
