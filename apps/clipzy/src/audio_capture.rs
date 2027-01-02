//! Records what the PC plays and the microphone with WASAPI.

use parking_lot::Mutex;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use clipzy_core::{AudioBuffer, AudioChunk, PcmFormat, StreamingAudioNormalizer};

use crate::{
    audio_devices::{
        AudioDevice, AudioSource, ChosenDevices, ComApartment, DeviceFinder, device_id, device_name,
    },
    thread_priority::{RealtimeTask, RealtimeThread},
};

use windows::Win32::{
    Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, WAVEFORMATEX,
    },
    System::Com::{CLSCTX_ALL, CoTaskMemFree},
};

/// About 2.5 s of 10 ms packets, so a late coordinator loses nothing.
const PACKET_QUEUE_CAPACITY: usize = 256;
/// How long Windows keeps audio that clipzy has not read yet. It adds no delay:
/// packets carry their own timestamps. Demanding games were measured holding
/// these threads back for up to 590 ms.
const CAPTURE_BUFFER_DURATION_100NS: i64 = 20_000_000; // 2 s
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long the reader of the packets waits before looking if it has to stop.
const PACKET_WAIT: Duration = Duration::from_millis(100);
/// How often a running worker checks whether it should record another device.
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

impl AudioSource {
    fn label(self) -> &'static str {
        match self {
            Self::SystemOutput => "PC AUDIO",
            Self::Microphone => "MICROPHONE",
        }
    }

    fn stream_flags(self) -> u32 {
        match self {
            Self::SystemOutput => AUDCLNT_STREAMFLAGS_LOOPBACK,
            Self::Microphone => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasapiFormat {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate_hz: u32,
    pub average_bytes_per_second: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub extra_data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct WasapiCaptureInfo {
    pub source: AudioSource,
    pub format: WasapiFormat,
    pub device: AudioDevice,
}

#[derive(Debug, Clone)]
pub struct WasapiPacket {
    /// WASAPI QPC timestamp, expressed in 100-nanosecond units.
    pub qpc_position_100ns: u64,
    pub frame_count: u32,
    /// Raw endpoint-format bytes. Empty when WASAPI marks the packet silent.
    pub data: Vec<u8>,
    pub silent: bool,
    pub discontinuity: bool,
    pub timestamp_error: bool,
}

#[derive(Default)]
struct AudioContinuityStats {
    packets: u64,
    discontinuities: u64,
    timestamp_errors: u64,
    gaps_over_2ms: u64,
    overlaps_over_2ms: u64,
    max_gap_100ns: u64,
    max_overlap_100ns: u64,
    expected_next_qpc_100ns: Option<i128>,
}

impl AudioContinuityStats {
    fn observe(&mut self, packet: &WasapiPacket, sample_rate_hz: u32) {
        self.packets += 1;
        if packet.discontinuity {
            self.discontinuities += 1;
        }
        if packet.timestamp_error {
            self.timestamp_errors += 1;
            self.expected_next_qpc_100ns = None;
            return;
        }

        let start = i128::from(packet.qpc_position_100ns);
        if let Some(expected) = self.expected_next_qpc_100ns {
            let delta = start - expected;
            if delta > 20_000 {
                self.gaps_over_2ms += 1;
                self.max_gap_100ns = self
                    .max_gap_100ns
                    .max(delta.min(i128::from(u64::MAX)) as u64);
            } else if delta < -20_000 {
                let overlap = -delta;
                self.overlaps_over_2ms += 1;
                self.max_overlap_100ns = self
                    .max_overlap_100ns
                    .max(overlap.min(i128::from(u64::MAX)) as u64);
            }
        }

        let duration = if sample_rate_hz == 0 {
            0
        } else {
            i128::from(packet.frame_count) * 10_000_000 / i128::from(sample_rate_hz)
        };
        self.expected_next_qpc_100ns = Some(start + duration);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioCaptureCounters {
    pub packets_delivered: u64,
    pub packets_dropped: u64,
    pub frames_delivered: u64,
}

/// Owns one audio source worker. Dropping it requests stop and joins the worker.
pub struct WasapiCaptureHandle {
    pub info: WasapiCaptureInfo,
    packets: Receiver<WasapiPacket>,
    stop: Arc<AtomicBool>,
    delivered: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    frames: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiCaptureHandle {
    pub fn start(source: AudioSource, chosen: ChosenDevices) -> Result<Self, String> {
        let (packet_tx, packets) = mpsc::sync_channel(PACKET_QUEUE_CAPACITY);
        let (startup_tx, startup_rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let delivered = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let frames = Arc::new(AtomicU64::new(0));

        let worker_stop = Arc::clone(&stop);
        let worker_delivered = Arc::clone(&delivered);
        let worker_dropped = Arc::clone(&dropped);
        let worker_frames = Arc::clone(&frames);
        let worker = thread::Builder::new()
            .name(match source {
                AudioSource::SystemOutput => "clipzy-audio-system".into(),
                AudioSource::Microphone => "clipzy-audio-microphone".into(),
            })
            .spawn(move || {
                let result = capture_worker(
                    source,
                    &chosen,
                    packet_tx,
                    worker_stop,
                    worker_delivered,
                    worker_dropped,
                    worker_frames,
                    &startup_tx,
                );
                if let Err(error) = result {
                    let _ = startup_tx.send(Err(error.clone()));
                    tracing::warn!(?source, %error, "Audio capture ended");
                }
            })
            .map_err(|error| format!("Could not start WASAPI worker: {error}"))?;

        match startup_rx.recv() {
            Ok(Ok(info)) => Ok(Self {
                info,
                packets,
                stop,
                delivered,
                dropped,
                frames,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(error) => {
                let _ = worker.join();
                Err(format!("WASAPI worker exited during startup: {error}"))
            }
        }
    }

    /// The caller must read regularly.
    pub fn next_packet(&self, wait: Duration) -> Result<WasapiPacket, RecvTimeoutError> {
        self.packets.recv_timeout(wait)
    }

    pub fn counters(&self) -> AudioCaptureCounters {
        AudioCaptureCounters {
            packets_delivered: self.delivered.load(Ordering::Relaxed),
            packets_dropped: self.dropped.load(Ordering::Relaxed),
            frames_delivered: self.frames.load(Ordering::Relaxed),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!(source = ?self.info.source, "The audio capture thread panicked");
        }
    }
}

impl Drop for WasapiCaptureHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture_worker(
    source: AudioSource,
    chosen: &ChosenDevices,
    sender: SyncSender<WasapiPacket>,
    stop: Arc<AtomicBool>,
    delivered: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    frames: Arc<AtomicU64>,
    startup: &SyncSender<Result<WasapiCaptureInfo, String>>,
) -> Result<(), String> {
    let _com = ComApartment::initialize()?;
    let priority = RealtimeThread::enter(RealtimeTask::Audio);
    let finder = DeviceFinder::new()?;
    let device = finder.find(source, chosen.get(source).as_deref())?;
    let opened = AudioDevice {
        id: device_id(&device).ok_or("Windows did not identify the audio device")?,
        name: device_name(&device),
    };

    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|error| format!("Could not activate {:?} audio client: {error}", source))?;
    let mix_format_ptr = unsafe { client.GetMixFormat() }
        .map_err(|error| format!("Could not get {:?} endpoint mix format: {error}", source))?;
    if mix_format_ptr.is_null() {
        return Err("WASAPI returned a null mix-format pointer".to_owned());
    }
    let format = unsafe { copy_wave_format(mix_format_ptr) };
    if format.channels == 0 || format.sample_rate_hz == 0 || format.block_align == 0 {
        unsafe { CoTaskMemFree(Some(mix_format_ptr.cast())) };
        return Err(format!(
            "The {:?} device returned an invalid mix format",
            source
        ));
    }
    let init_result = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            source.stream_flags(),
            CAPTURE_BUFFER_DURATION_100NS,
            0,
            mix_format_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(mix_format_ptr.cast())) };
    init_result
        .map_err(|error| format!("Could not initialize {:?} WASAPI stream: {error}", source))?;

    let buffer_frames = unsafe { client.GetBufferSize() }
        .map_err(|error| format!("Could not read {:?} buffer size: {error}", source))?;
    let capture: IAudioCaptureClient = unsafe { client.GetService() }
        .map_err(|error| format!("Could not obtain {:?} capture service: {error}", source))?;
    unsafe { client.Start() }
        .map_err(|error| format!("Could not start {:?} WASAPI stream: {error}", source))?;

    let info = WasapiCaptureInfo {
        source,
        format,
        device: opened,
    };
    chosen.keep(source, &info.device.id);
    let _ = startup.send(Ok(info.clone()));
    tracing::info!(
        ?source,
        sample_rate = info.format.sample_rate_hz,
        channels = info.format.channels,
        bits_per_sample = info.format.bits_per_sample,
        block_align = info.format.block_align,
        device = %info.device.name,
        device_id = %info.device.id,
        buffer_ms = u64::from(buffer_frames) * 1_000 / u64::from(info.format.sample_rate_hz),
        thread_priority = priority.label(),
        "Audio capture started"
    );

    let mut last_device_check = Instant::now();
    while !stop.load(Ordering::Acquire) {
        // A stream stays bound to the device it was opened on. When the user
        // picks another one, end this stream so the coordinator opens a new one.
        if last_device_check.elapsed() >= DEVICE_CHECK_INTERVAL {
            last_device_check = Instant::now();
            let current = finder
                .find(source, chosen.get(source).as_deref())
                .ok()
                .and_then(|device| device_id(&device));
            if current.is_some_and(|current| current != info.device.id) {
                tracing::info!(?source, "The audio device changed");
                break;
            }
        }

        let next_packet_frames = unsafe { capture.GetNextPacketSize() }
            .map_err(|error| format!("WASAPI GetNextPacketSize failed: {error}"))?;
        if next_packet_frames == 0 {
            thread::sleep(POLL_INTERVAL);
            continue;
        }

        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut frame_count = 0u32;
        let mut flags = 0u32;
        let mut qpc_position = 0u64;
        unsafe {
            capture.GetBuffer(
                &mut data_ptr,
                &mut frame_count,
                &mut flags,
                None,
                Some(&mut qpc_position),
            )
        }
        .map_err(|error| format!("WASAPI GetBuffer failed: {error}"))?;

        let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
        let data_len = (frame_count as usize).checked_mul(info.format.block_align as usize);
        let data = match data_len {
            Some(length) if !silent && !data_ptr.is_null() => {
                unsafe { std::slice::from_raw_parts(data_ptr, length) }.to_vec()
            }
            _ => Vec::new(),
        };
        let packet = WasapiPacket {
            qpc_position_100ns: qpc_position,
            frame_count,
            data,
            silent,
            discontinuity: flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0,
            timestamp_error: flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32) != 0,
        };

        // Release WASAPI-owned memory immediately; consumers only see our copy.
        unsafe { capture.ReleaseBuffer(frame_count) }
            .map_err(|error| format!("WASAPI ReleaseBuffer failed: {error}"))?;

        match sender.try_send(packet) {
            Ok(()) => {
                delivered.fetch_add(1, Ordering::Relaxed);
                frames.fetch_add(frame_count as u64, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => break,
        }
    }

    let _ = unsafe { client.Stop() };
    Ok(())
}

unsafe fn copy_wave_format(format: *const WAVEFORMATEX) -> WasapiFormat {
    let format = unsafe { &*format };
    let extra_len = format.cbSize as usize;
    let total_len = std::mem::size_of::<WAVEFORMATEX>().saturating_add(extra_len);
    let raw = unsafe {
        std::slice::from_raw_parts(format as *const WAVEFORMATEX as *const u8, total_len)
    };
    WasapiFormat {
        format_tag: format.wFormatTag,
        channels: format.nChannels,
        sample_rate_hz: format.nSamplesPerSec,
        average_bytes_per_second: format.nAvgBytesPerSec,
        block_align: format.nBlockAlign,
        bits_per_sample: format.wBitsPerSample,
        extra_data: raw[std::mem::size_of::<WAVEFORMATEX>()..].to_vec(),
    }
}

/// Records both sources, each on its own thread: a slow device does not delay the
/// other one or the video.
pub struct AudioRuntime {
    system_buffer: Arc<Mutex<AudioBuffer>>,
    microphone_buffer: Arc<Mutex<AudioBuffer>>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl AudioRuntime {
    /// `on_device` receives the device that each source records, or `None` if
    /// there is none.
    pub fn start(
        retention_ms: u64,
        chosen: &ChosenDevices,
        on_device: impl Fn(AudioSource, Option<AudioDevice>) + Clone + Send + 'static,
    ) -> Result<Self, String> {
        // 384 KB per second and source.
        const SOURCE_MEMORY_LIMIT: usize = 256 * 1024 * 1024;
        let system_buffer = Arc::new(Mutex::new(AudioBuffer::new(
            retention_ms,
            SOURCE_MEMORY_LIMIT,
        )));
        let microphone_buffer = Arc::new(Mutex::new(AudioBuffer::new(
            retention_ms,
            SOURCE_MEMORY_LIMIT,
        )));
        let mut runtime = Self {
            system_buffer,
            microphone_buffer,
            stop: Arc::new(AtomicBool::new(false)),
            workers: Vec::with_capacity(2),
        };
        for (source, buffer, name) in [
            (
                AudioSource::SystemOutput,
                Arc::clone(&runtime.system_buffer),
                "clipzy-audio-system-feed",
            ),
            (
                AudioSource::Microphone,
                Arc::clone(&runtime.microphone_buffer),
                "clipzy-audio-microphone-feed",
            ),
        ] {
            let stop = Arc::clone(&runtime.stop);
            let chosen = chosen.clone();
            let on_device = on_device.clone();
            let worker = thread::Builder::new()
                .name(name.to_owned())
                .spawn(move || {
                    let _priority = RealtimeThread::enter(RealtimeTask::Audio);
                    run_audio_source(
                        source,
                        &buffer,
                        &stop,
                        RECONNECT_DELAYS,
                        || WasapiCaptureHandle::start(source, chosen.clone()),
                        |device| on_device(source, device),
                    );
                })
                .map_err(|error| format!("Could not create audio coordinator: {error}"))?;
            runtime.workers.push(worker);
        }
        Ok(runtime)
    }
    pub fn system_buffer(&self) -> Arc<Mutex<AudioBuffer>> {
        Arc::clone(&self.system_buffer)
    }

    pub fn microphone_buffer(&self) -> Arc<Mutex<AudioBuffer>> {
        Arc::clone(&self.microphone_buffer)
    }
}

impl Drop for AudioRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                tracing::error!("An audio thread panicked while stopping");
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ReconnectDelays {
    /// After a working stream ended: device unplugged, or another one chosen.
    after_stream_end: Duration,
    /// After a device could not be opened, for example when none exists.
    after_failed_start: Duration,
}

const RECONNECT_DELAYS: ReconnectDelays = ReconnectDelays {
    after_stream_end: Duration::from_millis(200),
    after_failed_start: Duration::from_secs(2),
};

/// Keeps one source recording until `stop`, opening a device again whenever its
/// stream ends. The rolling buffer survives reconnection:
/// timestamps are absolute, so the interruption becomes a short silence.
fn run_audio_source(
    source: AudioSource,
    buffer: &Mutex<AudioBuffer>,
    stop: &AtomicBool,
    delays: ReconnectDelays,
    mut open: impl FnMut() -> Result<WasapiCaptureHandle, String>,
    on_device: impl Fn(Option<AudioDevice>),
) {
    let label = source.label();
    let mut next_attempt = Instant::now();
    let mut last_error = None;
    let mut streams_opened = 0_u32;

    while !stop.load(Ordering::Acquire) {
        if Instant::now() < next_attempt {
            thread::sleep(POLL_INTERVAL);
            continue;
        }
        let opened = open().and_then(|handle| {
            let format = pcm_format(&handle.info.format);
            let normalizer = StreamingAudioNormalizer::new(format.sample_rate_hz)
                .map_err(|error| format!("Unsupported {label} format: {error}"))?;
            Ok((handle, format, normalizer))
        });
        let (mut handle, format, mut normalizer) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                // Without a device this repeats for hours; log each cause once.
                if last_error.as_ref() != Some(&error) {
                    tracing::warn!(source = label, %error, "Audio source unavailable; clipzy keeps trying");
                    last_error = Some(error);
                    on_device(None);
                }
                next_attempt = Instant::now() + delays.after_failed_start;
                continue;
            }
        };
        last_error = None;
        on_device(Some(handle.info.device.clone()));
        streams_opened = streams_opened.saturating_add(1);
        if streams_opened > 1 {
            tracing::info!(source = label, streams_opened, "Audio source reconnected");
        }

        let mut stats = AudioContinuityStats::default();
        let mut last_diagnostics = Instant::now();
        while !stop.load(Ordering::Acquire) {
            let connected = drain_normalized_packets(
                &handle,
                &format,
                &mut normalizer,
                buffer,
                label,
                &mut stats,
            );
            if !connected {
                tracing::warn!(source = label, "Audio stream ended; reconnecting");
                break;
            }
            if last_diagnostics.elapsed() >= Duration::from_secs(5) {
                log_audio_continuity(label, handle.counters(), &stats);
                last_diagnostics = Instant::now();
            }
        }
        handle.stop();
        next_attempt = Instant::now() + delays.after_stream_end;
    }
}

fn pcm_format(format: &WasapiFormat) -> PcmFormat {
    PcmFormat {
        format_tag: format.format_tag,
        channels: format.channels,
        sample_rate_hz: format.sample_rate_hz,
        block_align: format.block_align,
        bits_per_sample: format.bits_per_sample,
        extra_data: format.extra_data.clone(),
    }
}

fn log_audio_continuity(
    source: &str,
    counters: AudioCaptureCounters,
    stats: &AudioContinuityStats,
) {
    tracing::info!(
        source,
        packets_delivered = counters.packets_delivered,
        packets_dropped = counters.packets_dropped,
        frames_delivered = counters.frames_delivered,
        packets_observed = stats.packets,
        discontinuities = stats.discontinuities,
        timestamp_errors = stats.timestamp_errors,
        gaps_over_2ms = stats.gaps_over_2ms,
        overlaps_over_2ms = stats.overlaps_over_2ms,
        max_gap_ms = stats.max_gap_100ns as f64 / 10_000.0,
        max_overlap_ms = stats.max_overlap_100ns as f64 / 10_000.0,
        "Audio status"
    );
}

/// Waits for packets and moves them into the rolling buffer. Returns `false` once the
/// worker has ended and nothing is left to read.
fn drain_normalized_packets(
    handle: &WasapiCaptureHandle,
    format: &PcmFormat,
    normalizer: &mut StreamingAudioNormalizer,
    buffer: &Mutex<AudioBuffer>,
    source_label: &str,
    stats: &mut AudioContinuityStats,
) -> bool {
    let mut wait = PACKET_WAIT;
    loop {
        let packet = match handle.next_packet(wait) {
            Ok(packet) => packet,
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        };
        wait = Duration::ZERO;
        stats.observe(&packet, format.sample_rate_hz);
        if packet.timestamp_error {
            normalizer.reset_on_next_packet();
            tracing::warn!(
                source = source_label,
                qpc_100ns = packet.qpc_position_100ns,
                "An audio packet had no valid timestamp"
            );
            continue;
        }
        if packet.discontinuity {
            tracing::warn!(
                source = source_label,
                qpc_100ns = packet.qpc_position_100ns,
                "Windows reported a gap in the audio"
            );
        }
        let normalized = match normalizer.push_packet(
            format,
            packet.qpc_position_100ns,
            packet.frame_count,
            &packet.data,
            packet.silent,
            packet.discontinuity,
        ) {
            Ok(Some(audio)) => audio,
            Ok(None) => continue,
            Err(error) => {
                normalizer.reset_on_next_packet();
                tracing::warn!(source = source_label, %error, "Could not convert an audio packet");
                continue;
            }
        };
        let start_100ns = match i64::try_from(normalized.start_100ns) {
            Ok(timestamp) => timestamp,
            Err(_) => {
                tracing::warn!(
                    source = source_label,
                    "An audio packet had an impossible timestamp"
                );
                continue;
            }
        };
        let chunk = match AudioChunk::new(start_100ns, normalized.samples) {
            Ok(chunk) => chunk,
            Err(error) => {
                tracing::warn!(source = source_label, %error, "A converted audio packet was not valid");
                continue;
            }
        };
        let mut buffer = buffer.lock();
        if let Err(error) = buffer.push(chunk) {
            tracing::warn!(source = source_label, %error, "Could not store an audio packet");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: ReconnectDelays = ReconnectDelays {
        after_stream_end: Duration::from_millis(1),
        after_failed_start: Duration::from_millis(1),
    };

    /// A 16-bit PCM stream that delivers 10 ms packets and then disappears, as
    /// an unplugged device does.
    fn ending_stream(
        channels: u16,
        sample_rate_hz: u32,
        start_100ns: u64,
        packets: u32,
        sample: i16,
    ) -> WasapiCaptureHandle {
        let (sender, receiver) = mpsc::sync_channel(PACKET_QUEUE_CAPACITY);
        let frame_count = sample_rate_hz / 100;
        for index in 0..packets {
            sender
                .send(WasapiPacket {
                    qpc_position_100ns: start_100ns + u64::from(index) * 100_000,
                    frame_count,
                    data: sample
                        .to_le_bytes()
                        .repeat((frame_count * u32::from(channels)) as usize),
                    silent: false,
                    discontinuity: index == 0,
                    timestamp_error: false,
                })
                .unwrap();
        }
        WasapiCaptureHandle {
            info: WasapiCaptureInfo {
                source: AudioSource::SystemOutput,
                format: WasapiFormat {
                    format_tag: 1,
                    channels,
                    sample_rate_hz,
                    average_bytes_per_second: sample_rate_hz * u32::from(channels) * 2,
                    block_align: channels * 2,
                    bits_per_sample: 16,
                    extra_data: Vec::new(),
                },
                device: AudioDevice {
                    id: "test".to_owned(),
                    name: format!("{sample_rate_hz} Hz"),
                },
            },
            packets: receiver,
            stop: Arc::default(),
            delivered: Arc::default(),
            dropped: Arc::default(),
            frames: Arc::default(),
            worker: None,
        }
    }

    #[test]
    fn audio_continues_after_losing_the_device() {
        let buffer = Mutex::new(AudioBuffer::new(30_000, 64 * 1024 * 1024));
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let devices = Mutex::new(Vec::new());
        run_audio_source(
            AudioSource::SystemOutput,
            &buffer,
            &stop,
            FAST,
            || {
                attempts += 1;
                match attempts {
                    1 => Ok(ending_stream(2, 48_000, 10_000_000, 20, 8_192)),
                    // Nothing plugged in for a moment.
                    2 | 3 => Err("no default device".to_owned()),
                    // Another device, with another format.
                    4 => Ok(ending_stream(1, 44_100, 20_000_000, 20, 16_384)),
                    _ => {
                        stop.store(true, Ordering::Release);
                        Err("test finished".to_owned())
                    }
                }
            },
            |device| devices.lock().push(device.map(|device| device.name)),
        );

        assert_eq!(attempts, 5);
        // The window is told about each device, and once that there is none.
        let expected = [Some("48000 Hz"), None, Some("44100 Hz"), None];
        assert_eq!(
            devices.into_inner(),
            expected.map(|name| name.map(str::to_owned))
        );
        let buffer = buffer.lock();
        assert_eq!(buffer.timeline_generation(), 0);
        let level = |start, end| {
            let audio = buffer.snapshot_range(start, end).unwrap();
            let samples: Vec<f32> = audio.chunks.into_iter().flat_map(|c| c.samples).collect();
            // At least 90% of the 200 ms each stream delivered.
            assert!(
                samples.len() > 2 * 48 * 180,
                "only {} samples",
                samples.len()
            );
            samples.iter().sum::<f32>() / samples.len() as f32
        };
        assert!((level(10_000_000, 12_000_000) - 0.25).abs() < 0.001);
        assert!((level(20_000_000, 22_000_000) - 0.5).abs() < 0.001);
        assert!(buffer.snapshot_range(13_000_000, 19_000_000).is_err());
    }

    /// `cargo test -p clipzy every_device_can_be_chosen -- --ignored --nocapture`
    #[test]
    #[ignore = "needs audio devices"]
    fn every_device_can_be_chosen_while_recording() {
        for source in [AudioSource::SystemOutput, AudioSource::Microphone] {
            let list = crate::audio_devices::list(source).unwrap();
            let chosen = ChosenDevices::default();
            let (sender, opened) = mpsc::channel();
            let _runtime = AudioRuntime::start(30_000, &chosen, move |from, device| {
                if from == source {
                    let _ = sender.send(device);
                }
            })
            .unwrap();
            let next = || opened.recv_timeout(Duration::from_secs(15)).unwrap();
            let mut recording = list
                .devices
                .iter()
                .find(|device| Some(&device.id) == list.default_id.as_ref())
                .cloned();
            assert_eq!(next(), recording);
            // Without a choice, the first device stays.
            assert_eq!(chosen.get(source), list.default_id);

            for device in &list.devices {
                if recording.as_ref() == Some(device) {
                    continue;
                }
                let mut config = clipzy_core::AppConfig::default();
                source.choose(&mut config, Some(device.id.clone()));
                chosen.set(&config);
                let started = Instant::now();
                assert_eq!(next().as_ref(), Some(device));
                println!("{source:?}: {} in {:?}", device.name, started.elapsed());
                recording = Some(device.clone());
            }
        }
    }

    #[test]
    fn stop_interrupts_the_wait_for_a_missing_device() {
        let buffer = Mutex::new(AudioBuffer::new(1_000, 1_000_000));
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| {
                run_audio_source(
                    AudioSource::Microphone,
                    &buffer,
                    &stop,
                    ReconnectDelays {
                        after_stream_end: Duration::from_secs(60),
                        after_failed_start: Duration::from_secs(60),
                    },
                    || Err("no microphone".to_owned()),
                    |_| {},
                );
            });
            thread::sleep(Duration::from_millis(30));
            stop.store(true, Ordering::Release);
        });
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
