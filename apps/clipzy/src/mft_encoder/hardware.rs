//! An encoder that runs on the graphics card and works through events.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::slice;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFDXGIDeviceManager,
    IMFMediaEvent, IMFMediaEventGenerator, IMFSample, IMFShutdown, IMFTransform,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_EVENT_MFT_INPUT_STREAM_ID, MF_SA_D3D11_AWARE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager,
    MFT_INPUT_STREAM_INFO, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_INFO, MFVideoFormat_NV12, MFVideoFormat_RGB32,
};
use windows::core::{HRESULT, IUnknown, Ref, implement};
use windows_core::Interface;

use super::HNS_PER_SECOND;
use super::discovery::{
    HardwareActivationCandidate, HardwareVendor, classify_hardware_vendor,
    enumerate_hardware_activation_candidates,
};
use super::media_types::{
    NEGOTIATED_SPS_UNRELIABLE, avoid_constant_bitrate, configure_h264_codec_properties,
    create_nv12_input_type, create_rgb32_input_type, h264_profile_label, log_rate_control,
    negotiated_h264_output_profile, negotiated_sps_forbids_reordering, no_b_frames_are_guaranteed,
    read_h264_format, set_h264_output_type_best_effort,
};
use super::samples::{
    MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG, MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG,
    MFT_INPUT_STREAM_WHOLE_SAMPLES_FLAG, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG, create_output_sample, read_output_sample,
};

use crate::encoded_segment::{H264Format, H264Sample};
use crate::gpu_scaler::GpuNv12PoolLedger;
use crate::h264_sps::sps_forbids_picture_reordering;

pub(super) struct PendingGpuPoolInput {
    pub(super) slot_index: usize,
    pub(super) source_timestamp_100ns: i64,
    pub(super) sample: IMFSample,
}

/// How long the encoder may keep half of the pool before clipzy changes to the
/// input path through system memory.
pub(super) const HELD_SAMPLES_TIMEOUT: Duration = Duration::from_secs(2);

/// Frees one pool surface when nothing uses its input sample any more, for
/// encoders that keep samples after their output (`MFT_INPUT_STREAM_HOLDS_BUFFERS`,
/// as in the AMD one). The output must also be complete, see `hold_matched_output`.
#[implement(IMFAsyncCallback)]
pub(super) struct HeldSampleRelease {
    pub(super) ledger: Arc<Mutex<GpuNv12PoolLedger>>,
    pub(super) slot_index: usize,
    pub(super) timestamp_100ns: i64,
}

impl IMFAsyncCallback_Impl for HeldSampleRelease_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        Err(HRESULT(0x8000_4001_u32 as i32).into())
    }

    fn Invoke(&self, _async_result: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
        self.ledger
            .lock()
            .release_held_sample(self.slot_index, self.timestamp_100ns);
        Ok(())
    }
}

pub(super) enum EncoderSignal {
    NeedInput(u32),
    HaveOutput,
    DrainComplete,
    Other,
}

/// Receives the events of the encoder on a Media Foundation thread and passes
/// them to the encoder thread.
#[implement(IMFAsyncCallback)]
pub(super) struct AsyncMftEventCallback {
    sender: Sender<Result<EncoderSignal, String>>,
}

impl IMFAsyncCallback_Impl for AsyncMftEventCallback_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        // E_NOTIMPL asks Media Foundation to use the documented default queue
        // and callback flags.
        Err(HRESULT(0x8000_4001_u32 as i32).into())
    }

    fn Invoke(&self, async_result: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
        let event_result = (|| {
            let async_result_ref = async_result
                .ok()
                .map_err(|error| format!("callback received a null IMFAsyncResult: {error}"))?;
            let state = unsafe { async_result_ref.GetState() }
                .map_err(|error| format!("could not retrieve async MFT event state: {error}"))?;
            let events: IMFMediaEventGenerator = state.cast().map_err(|error| {
                format!("async MFT event state did not contain its event generator: {error}")
            })?;
            let event = unsafe { events.EndGetEvent(async_result_ref) }
                .map_err(|error| format!("IMFMediaEventGenerator::EndGetEvent failed: {error}"))?;
            decode_async_mft_event(&event)
        })();

        // Never block the Media Foundation callback thread. The diagnostic
        // receiver is live until drain completion or a timeout.
        let _ = self.sender.send(event_result);
        Ok(())
    }
}

pub(super) fn decode_async_mft_event(event: &IMFMediaEvent) -> Result<EncoderSignal, String> {
    let status = unsafe { event.GetStatus() }
        .map_err(|error| format!("could not read asynchronous MFT event status: {error}"))?;
    if status.0 < 0 {
        return Err(format!(
            "asynchronous MFT reported event failure HRESULT 0x{:08X}",
            status.0 as u32
        ));
    }
    let event_type = unsafe { event.GetType() }
        .map_err(|error| format!("could not read asynchronous MFT event type: {error}"))?;
    if event_type == METransformNeedInput.0 as u32 {
        let stream_id =
            unsafe { event.GetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID) }.map_err(|error| {
                format!(
                    "METransformNeedInput did not include MF_EVENT_MFT_INPUT_STREAM_ID: {error}"
                )
            })?;
        Ok(EncoderSignal::NeedInput(stream_id))
    } else if event_type == METransformHaveOutput.0 as u32 {
        Ok(EncoderSignal::HaveOutput)
    } else if event_type == METransformDrainComplete.0 as u32 {
        Ok(EncoderSignal::DrainComplete)
    } else {
        Ok(EncoderSignal::Other)
    }
}

pub(super) fn process_async_output_once(
    transform: &IMFTransform,
    output_info: &MFT_OUTPUT_STREAM_INFO,
    fps: u32,
) -> Result<Option<H264Sample>, String> {
    // Some encoders bring their own output buffer; the others need one.
    let sample_to_provide = if output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG != 0 {
        None
    } else {
        Some(create_output_sample(output_info.cbSize.max(1))?)
    };
    let mut output = MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(sample_to_provide),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    };
    let mut status = 0u32;
    let result = unsafe { transform.ProcessOutput(0, slice::from_mut(&mut output), &mut status) };
    let sample = unsafe { ManuallyDrop::take(&mut output.pSample) };
    let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
    drop(events);
    match result {
        Ok(()) => {}
        Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
        Err(error) => {
            return Err(format!(
                "asynchronous H.264 MFT ProcessOutput failed after HAVE_OUTPUT (output flags=0x{:08X}, cbSize={}, client_sample_provided={}): {error}",
                output_info.dwFlags,
                output_info.cbSize,
                output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG == 0,
            ));
        }
    }
    let Some(sample) = sample else {
        return Ok(None);
    };
    let fallback_duration = HNS_PER_SECOND / i64::from(fps.max(1));
    read_output_sample(&sample, fallback_duration)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HardwareInputFormat {
    /// Same byte order as the screen images, so the encoder converts the colors.
    Rgb32,
    /// Compatibility path for hardware MFTs that only accept planar NV12.
    Nv12,
}

impl HardwareInputFormat {
    fn subtype(self) -> windows::core::GUID {
        match self {
            Self::Rgb32 => MFVideoFormat_RGB32,
            Self::Nv12 => MFVideoFormat_NV12,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Rgb32 => "RGB32 input (skips clipzy's per-pixel CPU BGRA→NV12 conversion)",
            Self::Nv12 => "NV12 input (GPU conversion when available; CPU fallback otherwise)",
        }
    }
}

/// Outputs after which a test releases each input sample, to reproduce the AMD
/// encoder on other cards.
#[cfg(test)]
pub(super) fn samples_held_for_test() -> usize {
    std::env::var("CLIPZY_TEST_HELD_SAMPLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

#[cfg(not(test))]
pub(super) const fn samples_held_for_test() -> usize {
    0
}

pub(super) struct AsyncMftH264Encoder {
    pub(super) transform: IMFTransform,
    _activation: IMFActivate,
    events: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    event_state: IUnknown,
    event_receiver: Receiver<Result<EncoderSignal, String>>,
    event_request_pending: bool,
    pub(super) drain_completed: bool,
    _shutdown: IMFShutdown,
    _dxgi_device_manager: Option<IMFDXGIDeviceManager>,
    pub(super) output_info: MFT_OUTPUT_STREAM_INFO,
    pub(super) input_stream_flags: u32,
    /// Pool surfaces are reused only after the MFT also releases its samples.
    pub(super) holds_input_samples: bool,
    #[cfg(test)]
    samples_kept_for_test: VecDeque<IMFSample>,
    pub(super) input_format: HardwareInputFormat,
    /// Whether the encoded images come out in the order they went in.
    pub(super) no_b_frames_guaranteed: bool,
    /// The guarantee above comes only from the SPS published at negotiation, so
    /// the SPS of the real stream must confirm it before any GOP is stored.
    ordering_relies_on_sps: bool,
    pub(super) input_credits: VecDeque<u32>,
    pub(super) width: u32,
    pub(super) height: u32,
    fps: u32,
    bitrate: u32,
    pub(super) backend_name: String,
}

impl AsyncMftH264Encoder {
    pub(super) fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop_seconds: u32,
    ) -> Result<Self, String> {
        let mut failures = Vec::new();

        // With RGB32 the driver converts the colors, which saves work here. Not
        // every encoder accepts it.
        for input_format in [HardwareInputFormat::Rgb32, HardwareInputFormat::Nv12] {
            // The AMD encoder accepts only NV12; tests can reproduce it anywhere.
            #[cfg(test)]
            if input_format == HardwareInputFormat::Rgb32
                && std::env::var_os("CLIPZY_TEST_NV12_ONLY").is_some()
            {
                continue;
            }
            let candidates = match enumerate_hardware_activation_candidates(&input_format.subtype())
            {
                Ok(candidates) => candidates,
                Err(error) => {
                    failures.push(format!("{} enumeration: {error}", input_format.label()));
                    continue;
                }
            };
            if candidates.is_empty() {
                failures.push(format!(
                    "No hardware H.264 MFT advertised {} input",
                    input_format.label()
                ));
                continue;
            }

            for candidate in candidates {
                match Self::activate(
                    candidate,
                    width,
                    height,
                    fps,
                    bitrate,
                    gop_seconds,
                    input_format,
                    None,
                ) {
                    Ok(encoder) => return Ok(encoder),
                    Err((name, error, activation)) => {
                        let _ = unsafe { activation.ShutdownObject() };
                        failures.push(format!("{name} with {}: {error}", input_format.label()));
                    }
                }
            }
        }

        Err(format!(
            "Hardware H.264 encoders were found, but none could be initialized for RGB32 or NV12 input:\n{}",
            failures.join("\n")
        ))
    }

    pub(super) fn new_gpu_surface(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop_seconds: u32,
    ) -> Result<Self, String> {
        let mut reset_token = 0u32;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }.map_err(|error| {
            format!("Could not create the encoder DXGI device manager: {error}")
        })?;
        let manager = manager.ok_or_else(|| {
            "Media Foundation returned no DXGI device manager for the GPU encoder".to_owned()
        })?;
        unsafe { manager.ResetDevice(device, reset_token) }.map_err(|error| {
            format!("Could not bind the live WGC D3D11 device to the encoder manager: {error}")
        })?;

        let candidates = enumerate_hardware_activation_candidates(&MFVideoFormat_NV12)?;
        if candidates.is_empty() {
            return Err(
                "No hardware H.264 MFT advertises NV12 input for the live WGC device".to_owned(),
            );
        }
        let mut failures = Vec::new();
        for candidate in candidates {
            match Self::activate(
                candidate,
                width,
                height,
                fps,
                bitrate,
                gop_seconds,
                HardwareInputFormat::Nv12,
                Some(manager.clone()),
            ) {
                Ok(encoder) => {
                    if encoder.input_stream_flags & MFT_INPUT_STREAM_WHOLE_SAMPLES_FLAG == 0 {
                        let name = encoder.backend_name.clone();
                        drop(encoder);
                        failures.push(format!("{name}: MFT_INPUT_STREAM_WHOLE_SAMPLES is not set"));
                        continue;
                    }
                    return Ok(encoder);
                }
                Err((name, error, activation)) => {
                    let _ = unsafe { activation.ShutdownObject() };
                    failures.push(format!("{name}: {error}"));
                }
            }
        }

        Err(format!(
            "No vendor-neutral D3D11-aware asynchronous hardware H.264 MFT could be initialized for GPU-surface input:\n{}",
            failures.join("\n")
        ))
    }

    fn activate(
        candidate: HardwareActivationCandidate,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop_seconds: u32,
        input_format: HardwareInputFormat,
        dxgi_device_manager: Option<IMFDXGIDeviceManager>,
    ) -> Result<Self, (String, String, IMFActivate)> {
        let HardwareActivationCandidate {
            activation,
            name,
            vendor_id,
        } = candidate;
        let result = (|| {
            let transform = unsafe { activation.ActivateObject::<IMFTransform>() }
                .map_err(|error| format!("activation failed: {error}"))?;
            let shutdown = transform
                .cast::<IMFShutdown>()
                .map_err(|error| format!("hardware MFT does not expose IMFShutdown: {error}"))?;
            let attributes = unsafe { transform.GetAttributes() }
                .map_err(|error| format!("could not read hardware MFT attributes: {error}"))?;
            unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                .map_err(|error| format!("could not unlock asynchronous hardware MFT: {error}"))?;
            let is_async = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }
                .map_err(|error| format!("could not query MF_TRANSFORM_ASYNC: {error}"))?;
            if is_async == 0 {
                return Err(
                    "activated hardware transform did not report MF_TRANSFORM_ASYNC=1".to_owned(),
                );
            }
            if let Some(manager) = dxgi_device_manager.as_ref() {
                let d3d11_aware = unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }
                    .map_err(|error| format!("could not query MF_SA_D3D11_AWARE: {error}"))?;
                if d3d11_aware == 0 {
                    return Err(
                        "hardware MFT is not D3D11-aware and cannot accept WGC GPU surfaces"
                            .to_owned(),
                    );
                }
                unsafe {
                    transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                }
                .map_err(|error| {
                    format!("hardware MFT rejected the live WGC DXGI device manager: {error}")
                })?;
            }

            let pads_to_constant_bitrate = vendor_id
                .as_deref()
                .is_some_and(|vendor| classify_hardware_vendor(vendor) == HardwareVendor::Amd)
                || cfg!(test) && std::env::var_os("CLIPZY_TEST_VARIABLE_BITRATE").is_some();
            if pads_to_constant_bitrate {
                avoid_constant_bitrate(&transform, bitrate);
            }
            let (requested_output_profile, _no_b_frames_output_type) =
                set_h264_output_type_best_effort(
                    &transform,
                    width,
                    height,
                    fps,
                    bitrate,
                    gop_seconds,
                )?;
            let input_type = match input_format {
                HardwareInputFormat::Rgb32 => create_rgb32_input_type(width, height, fps)?,
                HardwareInputFormat::Nv12 => create_nv12_input_type(width, height, fps)?,
            };
            unsafe { transform.SetInputType(0, &input_type, 0) }.map_err(|error| {
                format!(
                    "hardware MFT rejected {} input type: {error}",
                    input_format.label()
                )
            })?;
            // Setting the input can reset these options, so read them after both types
            // are set.
            let active_profile_after_input = negotiated_h264_output_profile(&transform);
            let output_profile = active_profile_after_input.unwrap_or(requested_output_profile);
            let property_confirmed_zero_after_input =
                configure_h264_codec_properties(&transform, output_profile);
            // As with the other controls, setting a media type may reset it.
            if pads_to_constant_bitrate {
                avoid_constant_bitrate(&transform, bitrate);
            }
            log_rate_control(&transform);
            let guaranteed_without_sps = no_b_frames_are_guaranteed(
                active_profile_after_input,
                property_confirmed_zero_after_input,
                false,
            );
            let no_b_frames_guaranteed =
                guaranteed_without_sps || negotiated_sps_forbids_reordering(&transform);
            if !no_b_frames_guaranteed {
                return Err(format!(
                    "hardware MFT did not confirm zero B pictures after input-type negotiation (requested {}, active {:?}); refusing unsafe FIFO timestamp association",
                    h264_profile_label(requested_output_profile),
                    active_profile_after_input.map(h264_profile_label)
                ));
            }

            // Query only after the input media type is committed: other stream
            // flags are not guaranteed to be accurate before negotiation.
            let mut input_info: MFT_INPUT_STREAM_INFO = unsafe { std::mem::zeroed() };
            let input_stream_flags =
                match unsafe { transform.GetInputStreamInfo(0, &mut input_info) } {
                    Ok(()) => input_info.dwFlags,
                    Err(error) => {
                        // Without this information every image gets a new buffer.
                        tracing::warn!(%error, "Could not ask the encoder about its input buffers");
                        0
                    }
                };
            let output_info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|error| {
                format!("could not inspect hardware MFT output stream: {error}")
            })?;
            let output_sample_contract = output_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG)
                != 0;
            let reusable_input = input_stream_flags & MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG != 0
                && input_stream_flags & MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG == 0
                && output_sample_contract;
            tracing::info!(
                input_stream_flags,
                input_does_not_addref =
                    input_stream_flags & MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG != 0,
                input_holds_buffers = input_stream_flags & MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG != 0,
                output_stream_flags = output_info.dwFlags,
                reusable_input_sample = reusable_input,
                "Encoder input"
            );
            tracing::info!(
                h264_profile = output_profile,
                h264_profile_name = h264_profile_label(output_profile),
                output_stream_flags = output_info.dwFlags,
                output_buffer_size = output_info.cbSize,
                mft_provides_samples =
                    output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG != 0,
                mft_can_provide_samples =
                    output_info.dwFlags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG != 0,
                no_b_frames_guaranteed,
                "Encoder output"
            );
            let events = transform
                .cast::<IMFMediaEventGenerator>()
                .map_err(|error| {
                    format!("hardware MFT does not expose IMFMediaEventGenerator: {error}")
                })?;
            unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
                .map_err(|error| format!("hardware MFT rejected BEGIN_STREAMING: {error}"))?;
            unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }
                .map_err(|error| format!("hardware MFT rejected START_OF_STREAM: {error}"))?;

            let (event_sender, event_receiver) = mpsc::channel();
            let callback: IMFAsyncCallback = AsyncMftEventCallback {
                sender: event_sender,
            }
            .into();
            let event_state = events.cast::<IUnknown>().map_err(|error| {
                format!("could not create hardware MFT callback state: {error}")
            })?;
            unsafe { events.BeginGetEvent(&callback, &event_state) }.map_err(|error| {
                format!("could not register hardware MFT event callback: {error}")
            })?;

            let vendor = vendor_id
                .as_deref()
                .map(classify_hardware_vendor)
                .map(HardwareVendor::label)
                .unwrap_or("unknown vendor");
            Ok(Self {
                transform,
                _activation: activation.clone(),
                events,
                callback,
                event_state,
                event_receiver,
                event_request_pending: true,
                drain_completed: false,
                _shutdown: shutdown,
                _dxgi_device_manager: dxgi_device_manager,
                output_info,
                input_stream_flags,
                holds_input_samples: input_stream_flags & MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG != 0
                    || samples_held_for_test() > 0,
                #[cfg(test)]
                samples_kept_for_test: VecDeque::new(),
                input_format,
                no_b_frames_guaranteed,
                ordering_relies_on_sps: !guaranteed_without_sps,
                input_credits: VecDeque::new(),
                width,
                height,
                fps,
                bitrate,
                backend_name: format!(
                    "Asynchronous Media Foundation hardware H.264 MFT — {name} ({vendor}); {}",
                    input_format.label()
                ),
            })
        })();

        result.map_err(|error| (name, error, activation))
    }

    fn rearm_event_request(&mut self) -> Result<(), String> {
        if self.event_request_pending {
            return Err("an asynchronous hardware MFT event request is already pending".to_owned());
        }
        unsafe { self.events.BeginGetEvent(&self.callback, &self.event_state) }
            .map_err(|error| format!("could not re-arm hardware MFT event callback: {error}"))?;
        self.event_request_pending = true;
        Ok(())
    }

    pub(super) fn receive_event(&mut self, timeout: Duration) -> Result<EncoderSignal, String> {
        if !self.event_request_pending {
            self.rearm_event_request()?;
        }
        let received = self.event_receiver.recv_timeout(timeout);
        // After an event there is no pending request until the next call asks for one.
        if received.is_ok() {
            self.event_request_pending = false;
        }
        received
            .map_err(|error| {
                format!("timed out or lost an asynchronous hardware MFT event: {error}")
            })?
            .map_err(|error| format!("asynchronous hardware MFT event failed: {error}"))
    }

    pub(super) fn try_receive_event(&mut self) -> Result<Option<EncoderSignal>, String> {
        // Ask for the next event only now, with the previous one fully handled. An
        // error then cannot leave a request pending while the encoder is destroyed.
        if !self.event_request_pending {
            self.rearm_event_request()?;
        }
        match self.event_receiver.try_recv() {
            Ok(result) => {
                self.event_request_pending = false;
                result
                    .map(Some)
                    .map_err(|error| format!("asynchronous hardware MFT event failed: {error}"))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.event_request_pending = false;
                Err("asynchronous hardware MFT event callback disconnected".to_owned())
            }
        }
    }

    /// Behaves like an encoder that lets go of each sample some outputs later.
    #[cfg(test)]
    pub(super) fn keep_sample_for_test(&mut self, sample: &IMFSample) {
        self.samples_kept_for_test.push_back(sample.clone());
        while self.samples_kept_for_test.len() > samples_held_for_test() {
            self.samples_kept_for_test.pop_front();
        }
    }

    /// Reads the format of the running stream once the MFT exposes it.
    pub(super) fn stream_format(&self) -> Result<Option<H264Format>, String> {
        let format = read_h264_format(
            &self.transform,
            self.width,
            self.height,
            self.fps,
            self.bitrate,
        )?;
        if let Some(format) = format.as_ref()
            && self.ordering_relies_on_sps
            && !sps_forbids_picture_reordering(&format.sequence_header)
        {
            NEGOTIATED_SPS_UNRELIABLE.store(true, Ordering::Relaxed);
            return Err(
                    "Hardware H.264 MFT changed its SPS after negotiation and no longer guarantees picture order"
                        .to_owned(),
                );
        }
        Ok(format)
    }

    pub(super) fn take_output_sample(&self, fps: u32) -> Result<Option<H264Sample>, String> {
        process_async_output_once(&self.transform, &self.output_info, fps)
    }

    /// Finishes the pending images, or cancels them if the driver does not answer.
    /// The callback must end before its objects are released.
    fn shutdown_before_drop(&mut self) {
        if !self.drain_completed {
            // A request must be pending to hear that the encoder finished.
            if !self.event_request_pending
                && let Err(error) = self.rearm_event_request()
            {
                tracing::warn!(%error, "Could not listen to the encoder while stopping it");
            }

            let end_of_stream = unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
            };
            let drain = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };

            let drain_messages_accepted = end_of_stream.is_ok() && drain.is_ok();
            if let Err(error) = &end_of_stream {
                tracing::warn!(%error, "Could not tell the encoder that the video ended");
            }
            if let Err(error) = &drain {
                tracing::warn!(%error, "Could not ask the encoder for its last images");
            }

            if drain_messages_accepted {
                let deadline = Instant::now() + Duration::from_secs(8);
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        tracing::warn!("The encoder took too long to finish");
                        break;
                    }
                    match self.receive_event(remaining.min(Duration::from_secs(2))) {
                        Ok(EncoderSignal::DrainComplete) => {
                            self.drain_completed = true;
                            break;
                        }
                        Ok(EncoderSignal::HaveOutput) => {
                            // Consume one output for each HAVE_OUTPUT event even
                            // while discarding data during error recovery.
                            if let Err(error) = self.take_output_sample(self.fps) {
                                tracing::warn!(%error, "Could not read the last images from the encoder");
                                break;
                            }
                        }
                        Ok(EncoderSignal::NeedInput(_)) | Ok(EncoderSignal::Other) => {}
                        Err(error) => {
                            tracing::warn!(%error, "The encoder stopped answering while stopping");
                            break;
                        }
                    }

                    if !self.drain_completed
                        && let Err(error) = self.rearm_event_request()
                    {
                        tracing::warn!(%error, "Could not keep listening to the encoder while stopping it");
                        break;
                    }
                }
            } else if self.event_request_pending {
                // If the driver rejected DRAIN, let the currently registered
                // callback finish once before releasing its callback/state refs.
                match self.event_receiver.recv_timeout(Duration::from_secs(2)) {
                    Ok(_) => self.event_request_pending = false,
                    Err(error) => {
                        tracing::warn!(%error, "The encoder still had a pending event when it stopped")
                    }
                }
            }
        }

        if self.drain_completed
            && let Err(error) = unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0)
            }
        {
            tracing::warn!(%error, "Could not end the encoder stream");
        }

        // This also shuts down the encoder itself; doing it twice confuses some
        // drivers.
        if let Err(error) = unsafe { self._activation.ShutdownObject() } {
            tracing::warn!(%error, "Could not shut down the encoder");
        }

        // The canceled request still reports back. Wait for it.
        if self.event_request_pending {
            match self.event_receiver.recv_timeout(Duration::from_secs(3)) {
                Ok(_) => self.event_request_pending = false,
                Err(error) => {
                    tracing::warn!(%error, "The encoder kept an event after shutting down")
                }
            }
        }
    }
}

impl Drop for AsyncMftH264Encoder {
    fn drop(&mut self) {
        self.shutdown_before_drop();
    }
}
