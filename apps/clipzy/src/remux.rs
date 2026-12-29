//! Writes a clip: packs the recorded H.264 into an MP4, without encoding it
//! again, and adds the sound as AAC.

use std::{
    collections::VecDeque,
    fs,
    ops::Range,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Instant,
};

use clipzy_core::{AudioChunk, AudioSnapshot, BufferSnapshot};
use tempfile::Builder;
use windows::{
    Win32::{
        Media::MediaFoundation::{
            IMFAttributes, IMFByteStream, IMFMediaType, IMFSinkWriter,
            MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
            MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
            MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
            MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
            MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE,
            MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_SINK_WRITER_DISABLE_THROTTLING,
            MF_SOURCE_READER_CONSTANTS, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
            MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
            MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType,
            MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
            MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFShutdown,
            MFStartup, MFVideoFormat_H264,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    },
    core::PCWSTR,
};

use crate::encoded_segment::{H264Format, H264Sample, H264Segment, decode_segment};

const MAX_SAMPLE_BYTES: usize = 64 * 1024 * 1024;
const MAX_EMPTY_READS: usize = 256;

#[derive(Debug)]
pub struct RemuxReport {
    pub output_path: PathBuf,
    pub bytes_written: u64,
    /// All compressed samples written to the MP4, including decoder preroll.
    pub samples_written: u64,
    /// Samples inside the visible edit-list presentation window.
    pub presented_samples: u64,
    /// Largest PTS interval between adjacent visible compressed samples.
    pub max_visible_frame_gap_100ns: u64,
    pub duration_ms: u64,
    /// Zero if the clip has no sound.
    pub audio_samples: u64,
}

struct MediaFoundationSession;

impl MediaFoundationSession {
    fn start() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("Could not initialize COM for MP4 remuxing: {error}"))?;
        if let Err(error) = unsafe { MFStartup(MF_VERSION, 0) } {
            unsafe { CoUninitialize() };
            return Err(format!("Could not start Windows Media Foundation: {error}"));
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundationSession {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
        unsafe { CoUninitialize() };
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn pack_ratio(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn create_output_media_type(format: &H264Format) -> Result<IMFMediaType, String> {
    let media_type = unsafe { MFCreateMediaType() }
        .map_err(|error| format!("Could not create final MP4 media type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }
        .map_err(|error| format!("Could not set final MP4 major type: {error}"))?;
    unsafe { media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }
        .map_err(|error| format!("Could not set final MP4 codec: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(format.width, format.height)) }
        .map_err(|error| format!("Could not set final MP4 dimensions: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(format.frame_rate, 1)) }
        .map_err(|error| format!("Could not set final MP4 frame rate: {error}"))?;
    unsafe { media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1)) }
        .map_err(|error| format!("Could not set final MP4 pixel aspect ratio: {error}"))?;
    unsafe { media_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2) }
        .map_err(|error| format!("Could not set final MP4 interlace mode: {error}"))?;
    unsafe { media_type.SetUINT32(&MF_MT_AVG_BITRATE, format.bitrate) }
        .map_err(|error| format!("Could not set final MP4 bitrate: {error}"))?;
    if format.profile != 0 {
        unsafe { media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, format.profile) }
            .map_err(|error| format!("Could not set final MP4 H.264 profile: {error}"))?;
    }
    if format.level != 0 {
        unsafe { media_type.SetUINT32(&MF_MT_MPEG2_LEVEL, format.level) }
            .map_err(|error| format!("Could not set final MP4 H.264 level: {error}"))?;
    }
    unsafe { media_type.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &format.sequence_header) }
        .map_err(|error| format!("Could not set final MP4 SPS/PPS sequence header: {error}"))?;
    Ok(media_type)
}

const AUDIO_SAMPLE_RATE: u32 = 48_000;
const AUDIO_CHANNEL_COUNT: u32 = 2;
const AUDIO_BITS_PER_SAMPLE: u32 = 16;
const AUDIO_BLOCK_ALIGNMENT: u32 = AUDIO_CHANNEL_COUNT * (AUDIO_BITS_PER_SAMPLE / 8);
const AAC_BYTES_PER_SECOND: u32 = 24_000; // 192 kbps stereo AAC-LC

fn create_audio_media_types() -> Result<(IMFMediaType, IMFMediaType), String> {
    let output = unsafe { MFCreateMediaType() }
        .map_err(|error| format!("Could not create AAC output media type: {error}"))?;
    unsafe { output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio) }
        .map_err(|error| format!("Could not set AAC major type: {error}"))?;
    unsafe { output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC) }
        .map_err(|error| format!("Could not set AAC output subtype: {error}"))?;
    unsafe { output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNEL_COUNT) }
        .map_err(|error| format!("Could not set AAC channel count: {error}"))?;
    unsafe { output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE) }
        .map_err(|error| format!("Could not set AAC sample rate: {error}"))?;
    unsafe { output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, AUDIO_BITS_PER_SAMPLE) }
        .map_err(|error| format!("Could not set AAC bit depth: {error}"))?;
    unsafe { output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SECOND) }
        .map_err(|error| format!("Could not set AAC bitrate: {error}"))?;
    unsafe { output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29) }
        .map_err(|error| format!("Could not set AAC-LC profile: {error}"))?;
    unsafe { output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0) }
        .map_err(|error| format!("Could not set raw AAC payload mode: {error}"))?;

    let input = unsafe { MFCreateMediaType() }
        .map_err(|error| format!("Could not create PCM input media type: {error}"))?;
    unsafe { input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio) }
        .map_err(|error| format!("Could not set PCM major type: {error}"))?;
    unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM) }
        .map_err(|error| format!("Could not set PCM input subtype: {error}"))?;
    unsafe { input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNEL_COUNT) }
        .map_err(|error| format!("Could not set PCM channel count: {error}"))?;
    unsafe { input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE) }
        .map_err(|error| format!("Could not set PCM sample rate: {error}"))?;
    unsafe { input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, AUDIO_BITS_PER_SAMPLE) }
        .map_err(|error| format!("Could not set PCM bit depth: {error}"))?;
    unsafe { input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, AUDIO_BLOCK_ALIGNMENT) }
        .map_err(|error| format!("Could not set PCM block alignment: {error}"))?;
    unsafe {
        input.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_SAMPLE_RATE * AUDIO_BLOCK_ALIGNMENT,
        )
    }
    .map_err(|error| format!("Could not set PCM byte rate: {error}"))?;
    Ok((output, input))
}

const AUDIO_MIX_SAMPLE_RATE: i64 = 48_000;
const HNS_PER_SECOND: i64 = 10_000_000;

/// Look-ahead of the peak limiter: 5 ms at 48 kHz.
const LIMITER_LOOKAHEAD_FRAMES: usize = 240;
/// Per-frame recovery toward full volume, about 100 ms at 48 kHz.
const LIMITER_RELEASE: f32 = 1.0 / 4_800.0;

/// Keeps a stereo mix within [-1, 1] by turning the volume down smoothly around
/// each peak instead of bending the waveform. The gain reaches its target
/// before the peak arrives and is shared by both channels, so the stereo image
/// does not move. A mix that never exceeds full scale is left untouched.
///
/// Every block holds `block_frames` stereo frames, except the last one, which
/// may be shorter.
fn limit_peaks(blocks: &mut [Vec<f32>], block_frames: usize) {
    if !blocks.iter().flatten().any(|sample| sample.abs() > 1.0) {
        return;
    }
    let frame_count = blocks.iter().map(|block| block.len() / 2).sum::<usize>();
    let window = LIMITER_LOOKAHEAD_FRAMES + 1;

    // Frames inside the look-ahead window that may still set the lowest gain,
    // ordered by frame with strictly increasing gains.
    let mut lowest: VecDeque<(usize, f32)> = VecDeque::with_capacity(window);
    let mut next_frame = 0;
    let mut envelope = 1.0_f32;
    // The moving average of the envelope removes gain steps. Each averaged
    // value already covers the current frame, so the result never exceeds the
    // gain that frame needs.
    let mut history = vec![1.0_f32; window];
    let mut history_sum = window as f64;

    for frame in 0..frame_count {
        while next_frame < frame_count && next_frame <= frame + LIMITER_LOOKAHEAD_FRAMES {
            let block = &blocks[next_frame / block_frames];
            let index = (next_frame % block_frames) * 2;
            let peak = block[index].abs().max(block[index + 1].abs());
            let needed = if peak > 1.0 { 1.0 / peak } else { 1.0 };
            while lowest.back().is_some_and(|&(_, gain)| gain >= needed) {
                lowest.pop_back();
            }
            lowest.push_back((next_frame, needed));
            next_frame += 1;
        }
        while lowest.front().is_some_and(|&(index, _)| index < frame) {
            lowest.pop_front();
        }
        let target = lowest.front().map_or(1.0, |&(_, gain)| gain);

        let mut recovered = envelope + (1.0 - envelope) * LIMITER_RELEASE;
        if recovered > 0.999_9 {
            recovered = 1.0;
        }
        envelope = recovered.min(target);

        if frame == 0 {
            history.fill(envelope);
            history_sum = f64::from(envelope) * window as f64;
        } else {
            let slot = &mut history[frame % window];
            history_sum += f64::from(envelope) - f64::from(*slot);
            *slot = envelope;
        }
        let gain = (history_sum / window as f64) as f32;

        let block = &mut blocks[frame / block_frames];
        let index = (frame % block_frames) * 2;
        for sample in &mut block[index..index + 2] {
            *sample = (*sample * gain).clamp(-1.0, 1.0);
        }
    }
}

/// Mix independently timestamped stereo snapshots into one clip-aligned PCM
/// stream. Missing intervals remain silent; source gains are applied before
/// summing, and the final limiter prevents integer PCM conversion from clipping.
fn mix_audio_snapshots(
    system: Option<&AudioSnapshot>,
    microphone: Option<&AudioSnapshot>,
    system_gain_percent: u8,
    microphone_gain_percent: u8,
) -> Result<Option<AudioSnapshot>, String> {
    let template = match (system, microphone) {
        (Some(a), Some(b)) => {
            if a.requested_start_100ns != b.requested_start_100ns
                || a.requested_end_100ns != b.requested_end_100ns
            {
                return Err(
                    "Audio sources do not share the same requested replay interval".to_owned(),
                );
            }
            Some(a)
        }
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let Some(template) = template else {
        return Ok(None);
    };
    let duration_100ns = template
        .requested_end_100ns
        .checked_sub(template.requested_start_100ns)
        .filter(|duration| *duration > 0)
        .ok_or_else(|| "Mixed audio replay interval is invalid".to_owned())?;
    let frame_count = usize::try_from(
        (i128::from(duration_100ns) * i128::from(AUDIO_MIX_SAMPLE_RATE)
            + i128::from(HNS_PER_SECOND / 2))
            / i128::from(HNS_PER_SECOND),
    )
    .map_err(|_| "Mixed audio replay is too large".to_owned())?;
    // 500 ms PCM blocks keep the AAC Sink Writer call count bounded while
    // preserving enough timestamp granularity for interleaving with video.
    // The previous 100 ms blocks required about 300 synchronous WriteSample
    // calls for a 30-second replay. Larger blocks reduce that call count while
    // preserving the exact frame count and contiguous timestamps.
    const MIX_CHUNK_FRAMES: usize = 24_000;
    let system_gain = f32::from(system_gain_percent.min(100)) / 100.0;
    let microphone_gain = f32::from(microphone_gain_percent.min(100)) / 100.0;
    let block_count = frame_count.div_ceil(MIX_CHUNK_FRAMES);
    let mut timestamps = Vec::with_capacity(block_count);
    let mut blocks: Vec<Vec<f32>> = Vec::with_capacity(block_count);

    // Mix incrementally in 500 ms blocks. This keeps peak working memory
    // bounded even when the configured replay duration is several minutes.
    for block_start in (0..frame_count).step_by(MIX_CHUNK_FRAMES) {
        let block_frames = (frame_count - block_start).min(MIX_CHUNK_FRAMES);
        let mut mixed = vec![0.0f32; block_frames * 2];
        let block_end = block_start + block_frames;

        for (snapshot, gain, source_name) in [
            (system, system_gain, "PC AUDIO"),
            (microphone, microphone_gain, "MICROPHONE"),
        ] {
            let Some(snapshot) = snapshot else { continue };
            if gain == 0.0 {
                continue;
            }
            for chunk in &snapshot.chunks {
                if chunk.samples.len() % 2 != 0 {
                    return Err(format!("{source_name} contains an incomplete stereo frame"));
                }
                let relative = chunk
                    .start_100ns
                    .saturating_sub(template.requested_start_100ns);
                let chunk_start_frame = usize::try_from(
                    (i128::from(relative) * i128::from(AUDIO_MIX_SAMPLE_RATE)
                        + i128::from(HNS_PER_SECOND / 2))
                        / i128::from(HNS_PER_SECOND),
                )
                .unwrap_or(usize::MAX);
                let chunk_end_frame = chunk_start_frame.saturating_add(chunk.frame_count());
                let overlap_start = block_start.max(chunk_start_frame);
                let overlap_end = block_end.min(chunk_end_frame);
                if overlap_end <= overlap_start {
                    continue;
                }

                let source_start = (overlap_start - chunk_start_frame) * 2;
                let destination_start = (overlap_start - block_start) * 2;
                let sample_count = (overlap_end - overlap_start) * 2;
                for offset in 0..sample_count {
                    let sample = chunk.samples[source_start + offset];
                    let finite = if sample.is_finite() { sample } else { 0.0 };
                    mixed[destination_start + offset] += finite * gain;
                }
            }
        }

        let offset_100ns = i128::try_from(block_start).unwrap_or(i128::MAX)
            * i128::from(HNS_PER_SECOND)
            / i128::from(AUDIO_MIX_SAMPLE_RATE);
        let timestamp = i128::from(template.requested_start_100ns) + offset_100ns;
        let timestamp = i64::try_from(timestamp)
            .map_err(|_| "Mixed audio chunk timestamp overflow".to_owned())?;
        timestamps.push(timestamp);
        blocks.push(mixed);
    }

    limit_peaks(&mut blocks, MIX_CHUNK_FRAMES);
    let chunks = timestamps
        .into_iter()
        .zip(blocks)
        .map(|(timestamp, mixed)| {
            AudioChunk::new(timestamp, mixed)
                .map_err(|error| format!("Could not construct a mixed audio chunk: {error}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Some(AudioSnapshot {
        requested_start_100ns: template.requested_start_100ns,
        requested_end_100ns: template.requested_end_100ns,
        timeline_generation: template.timeline_generation,
        chunks,
    }))
}

fn audio_chunk_media_time(
    snapshot: &AudioSnapshot,
    chunk: &clipzy_core::AudioChunk,
) -> Result<i64, String> {
    let clip_relative = chunk
        .start_100ns
        .checked_sub(snapshot.requested_start_100ns)
        .ok_or_else(|| "Audio chunk timestamp underflow relative to the replay start".to_owned())?;
    if clip_relative < 0 {
        return Err("Audio chunk starts before the requested replay interval".to_owned());
    }
    Ok(clip_relative)
}

fn make_pcm_sample(
    snapshot: &AudioSnapshot,
    chunk: &clipzy_core::AudioChunk,
) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
    if chunk.samples.is_empty() || !chunk.samples.len().is_multiple_of(2) {
        return Err("Audio snapshot contains an invalid interleaved stereo chunk".to_owned());
    }
    let mut pcm = Vec::with_capacity(chunk.samples.len() * 2);
    for sample in &chunk.samples {
        let finite = if sample.is_finite() { *sample } else { 0.0 };
        let clipped = finite.clamp(-1.0, 1.0);
        let value = if clipped <= -1.0 {
            i16::MIN
        } else {
            (clipped * i16::MAX as f32).round() as i16
        };
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    if pcm.len() > MAX_SAMPLE_BYTES || pcm.len() > u32::MAX as usize {
        return Err("PCM audio chunk exceeds the safe Media Foundation sample size".to_owned());
    }
    let output = unsafe { MFCreateSample() }
        .map_err(|error| format!("Could not allocate PCM audio sample: {error}"))?;
    let buffer = unsafe { MFCreateMemoryBuffer(pcm.len() as u32) }
        .map_err(|error| format!("Could not allocate PCM audio buffer: {error}"))?;
    let mut destination = std::ptr::null_mut();
    unsafe { buffer.Lock(&mut destination, None, None) }
        .map_err(|error| format!("Could not lock PCM audio buffer: {error}"))?;
    unsafe { std::ptr::copy_nonoverlapping(pcm.as_ptr(), destination.cast::<u8>(), pcm.len()) };
    unsafe { buffer.Unlock() }
        .map_err(|error| format!("Could not unlock PCM audio buffer: {error}"))?;
    unsafe { buffer.SetCurrentLength(pcm.len() as u32) }
        .map_err(|error| format!("Could not set PCM audio buffer length: {error}"))?;
    unsafe { output.AddBuffer(&buffer) }
        .map_err(|error| format!("Could not attach PCM data to audio sample: {error}"))?;
    let media_time = audio_chunk_media_time(snapshot, chunk)?;
    unsafe { output.SetSampleTime(media_time) }
        .map_err(|error| format!("Could not set PCM audio timestamp: {error}"))?;
    let duration = i64::try_from(chunk.duration_100ns())
        .map_err(|_| "PCM audio duration exceeds Media Foundation limits".to_owned())?;
    unsafe { output.SetSampleDuration(duration.max(1)) }
        .map_err(|error| format!("Could not set PCM audio duration: {error}"))?;
    Ok(output)
}

struct AudioTrack<'a> {
    stream: u32,
    audio: &'a AudioSnapshot,
    next_chunk: usize,
}

impl AudioTrack<'_> {
    /// Writes the audio that starts at `until_100ns` or before. The Sink Writer
    /// needs the samples of both tracks in time order: writing all the video
    /// first can block it forever.
    fn write_until(&mut self, writer: &IMFSinkWriter, until_100ns: i64) -> Result<(), String> {
        while let Some(chunk) = self.audio.chunks.get(self.next_chunk) {
            if audio_chunk_media_time(self.audio, chunk)? > until_100ns {
                break;
            }
            let sample = make_pcm_sample(self.audio, chunk)?;
            unsafe { writer.WriteSample(self.stream, &sample) }
                .map_err(|error| format!("Could not write audio to the MP4: {error}"))?;
            self.next_chunk += 1;
        }
        Ok(())
    }
}

/// Follows the video samples written so far.
struct VideoTrack {
    stream: u32,
    format: H264Format,
    /// The part of the timeline that the clip shows.
    visible_100ns: Range<i64>,
    first_pts_100ns: Option<i64>,
    last_pts_100ns: Option<i64>,
    last_visible_100ns: Option<i64>,
    samples: u64,
    visible_samples: u64,
    longest_gap_100ns: i64,
}

impl VideoTrack {
    fn write_gop(
        &mut self,
        writer: &IMFSinkWriter,
        gop: &H264Segment,
        audio: &mut Option<AudioTrack<'_>>,
    ) -> Result<(), String> {
        if gop.format != self.format {
            return Err("The encoder settings changed in the middle of the replay".to_owned());
        }
        if !gop.samples.first().is_some_and(|sample| sample.keyframe) {
            return Err("A piece of the replay does not begin with a keyframe".to_owned());
        }
        for encoded in &gop.samples {
            self.note_visible(encoded.pts_100ns);
            let first = *self.first_pts_100ns.get_or_insert(encoded.pts_100ns);
            let pts = encoded.pts_100ns - first;
            if self.last_pts_100ns.is_some_and(|last| pts <= last) {
                return Err("The video timestamps do not increase".to_owned());
            }
            if let Some(audio) = audio {
                audio.write_until(writer, pts - 1)?;
            }
            let sample = make_compressed_sample(encoded, pts)?;
            unsafe { writer.WriteSample(self.stream, &sample) }
                .map_err(|error| format!("Could not write video to the MP4: {error}"))?;
            // With equal timestamps the video goes first.
            if let Some(audio) = audio {
                audio.write_until(writer, pts)?;
            }
            self.last_pts_100ns = Some(pts);
            self.samples += 1;
        }
        Ok(())
    }

    fn note_visible(&mut self, pts_100ns: i64) {
        if !self.visible_100ns.contains(&pts_100ns) {
            return;
        }
        if let Some(previous) = self.last_visible_100ns.replace(pts_100ns) {
            self.longest_gap_100ns = self.longest_gap_100ns.max(pts_100ns - previous);
        }
        self.visible_samples += 1;
    }
}
fn make_compressed_sample(
    sample: &H264Sample,
    output_time: i64,
) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
    if sample.data.is_empty()
        || sample.data.len() > MAX_SAMPLE_BYTES
        || sample.data.len() > u32::MAX as usize
    {
        return Err("An encoded H.264 sample has an invalid size".to_owned());
    }
    let output = unsafe { MFCreateSample() }
        .map_err(|error| format!("Could not allocate MP4 output sample: {error}"))?;
    let buffer = unsafe { MFCreateMemoryBuffer(sample.data.len() as u32) }
        .map_err(|error| format!("Could not allocate MP4 H.264 buffer: {error}"))?;
    let mut destination = std::ptr::null_mut();
    unsafe { buffer.Lock(&mut destination, None, None) }
        .map_err(|error| format!("Could not lock MP4 H.264 buffer: {error}"))?;
    unsafe { std::ptr::copy_nonoverlapping(sample.data.as_ptr(), destination, sample.data.len()) };
    unsafe { buffer.Unlock() }
        .map_err(|error| format!("Could not unlock MP4 H.264 buffer: {error}"))?;
    unsafe { buffer.SetCurrentLength(sample.data.len() as u32) }
        .map_err(|error| format!("Could not set MP4 H.264 buffer length: {error}"))?;
    unsafe { output.AddBuffer(&buffer) }
        .map_err(|error| format!("Could not attach H.264 data to MP4 sample: {error}"))?;
    unsafe { output.SetSampleTime(output_time) }
        .map_err(|error| format!("Could not set MP4 sample timestamp: {error}"))?;
    unsafe { output.SetSampleDuration(sample.duration_100ns.max(1)) }
        .map_err(|error| format!("Could not set MP4 sample duration: {error}"))?;
    unsafe {
        output.SetUINT32(
            &windows::Win32::Media::MediaFoundation::MFSampleExtension_CleanPoint,
            if sample.keyframe { 1 } else { 0 },
        )
    }
    .map_err(|error| format!("Could not mark H.264 keyframe in MP4: {error}"))?;
    Ok(output)
}

/// Reads a whole track back. Returns its samples and its duration in ms.
fn read_track(path: &Path, stream: MF_SOURCE_READER_CONSTANTS) -> Result<(u64, u64), String> {
    let wide = wide_path(path);
    let reader =
        unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None::<&IMFAttributes>) }
            .map_err(|error| format!("Could not reopen the MP4: {error}"))?;
    let end_of_stream = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
    let mut samples = 0_u64;
    let mut end_100ns = 0_i64;
    let mut empty_reads = 0;
    loop {
        let mut flags = 0;
        let mut sample = None;
        unsafe {
            reader.ReadSample(
                stream.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        }
        .map_err(|error| format!("Could not read the MP4 back: {error}"))?;
        if let Some(sample) = sample {
            let time = unsafe { sample.GetSampleTime() }
                .map_err(|error| format!("An MP4 sample has no timestamp: {error}"))?;
            let duration = unsafe { sample.GetSampleDuration() }.unwrap_or(1).max(1);
            end_100ns = end_100ns.max(time + duration);
            samples += 1;
            empty_reads = 0;
        } else if flags & end_of_stream == 0 {
            empty_reads += 1;
            if empty_reads > MAX_EMPTY_READS {
                return Err("The MP4 stopped returning samples before its end".to_owned());
            }
        }
        if flags & end_of_stream != 0 {
            break;
        }
    }
    let duration_ms = (end_100ns / 10_000) as u64;
    if samples == 0 || duration_ms == 0 {
        return Err("The MP4 has an empty track".to_owned());
    }
    Ok((samples, duration_ms))
}

fn create_writer(path: &Path) -> Result<IMFSinkWriter, String> {
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 1) }
        .map_err(|error| format!("Could not create the MP4 writer settings: {error}"))?;
    let attributes = attributes.ok_or_else(|| "Windows returned no writer settings".to_owned())?;
    // Throttling slows down callers that write faster than real time, which is
    // exactly what saving a replay does.
    unsafe { attributes.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1) }
        .map_err(|error| format!("Could not disable throttling in the MP4 writer: {error}"))?;
    let wide = wide_path(path);
    unsafe {
        MFCreateSinkWriterFromURL(
            PCWSTR(wide.as_ptr()),
            None::<&IMFByteStream>,
            Some(&attributes),
        )
    }
    .map_err(|error| format!("Could not create the MP4: {error}"))
}

fn add_track(
    writer: &IMFSinkWriter,
    output: &IMFMediaType,
    input: &IMFMediaType,
) -> Result<u32, String> {
    let add = || unsafe {
        let stream = writer.AddStream(output)?;
        writer.SetInputMediaType(stream, input, None::<&IMFAttributes>)?;
        Ok(stream)
    };
    add().map_err(|error: windows::core::Error| format!("Could not add an MP4 track: {error}"))
}

/// Writes `snapshot` to a new MP4. The file gets its final name only after both
/// tracks were read back, so a clip that exists is a clip that plays.
fn write_clip(
    snapshot: &BufferSnapshot,
    audio: Option<&AudioSnapshot>,
    output_path: &Path,
) -> Result<RemuxReport, String> {
    let started = Instant::now();
    if !snapshot.is_complete() {
        return Err("The replay has a gap in the requested interval".to_owned());
    }
    let folder = output_path
        .parent()
        .ok_or_else(|| "The clip path has no folder".to_owned())?;
    fs::create_dir_all(folder)
        .map_err(|error| format!("Could not create the clips folder: {error}"))?;
    if output_path.exists() {
        return Err(format!("{} already exists", output_path.display()));
    }
    let work_folder = Builder::new()
        .prefix("clipzy-remux-")
        .tempdir_in(folder)
        .map_err(|error| format!("Could not create a temporary folder: {error}"))?;
    let partial = work_folder.path().join("clip.mp4");
    let _media_foundation = MediaFoundationSession::start()?;

    let read_gop = |index: usize| {
        let segment = &snapshot.segments[index];
        let bytes = segment
            .read_bytes()
            .map_err(|error| format!("Could not read the replay: {error}"))?;
        let mut gop =
            decode_segment(&bytes).map_err(|error| format!("The replay is damaged: {error}"))?;
        // The last image before an interruption stays until the video continues.
        if let Some(last) = gop.samples.last_mut() {
            let end_100ns = (segment.end_ms() * 10_000) as i64;
            last.duration_100ns = last.duration_100ns.max(end_100ns - last.pts_100ns);
        }
        Ok::<_, String>(gop)
    };
    let first_gop = read_gop(0)?;
    let first_pts_100ns = first_gop
        .samples
        .first()
        .ok_or_else(|| "The replay starts with an empty piece".to_owned())?
        .pts_100ns;
    let visible_100ns =
        (snapshot.requested_start_ms * 10_000) as i64..(snapshot.requested_end_ms * 10_000) as i64;

    let writer = create_writer(&partial)?;
    // The video is copied, not encoded again: both sides have the same type.
    let video_type = create_output_media_type(&first_gop.format)?;
    let mut video = VideoTrack {
        stream: add_track(&writer, &video_type, &video_type)?,
        format: first_gop.format.clone(),
        visible_100ns: visible_100ns.clone(),
        first_pts_100ns: None,
        last_pts_100ns: None,
        last_visible_100ns: None,
        samples: 0,
        visible_samples: 0,
        longest_gap_100ns: 0,
    };
    let mut audio = match audio.filter(|audio| !audio.is_empty()) {
        Some(audio) => {
            let (aac, pcm) = create_audio_media_types()?;
            Some(AudioTrack {
                stream: add_track(&writer, &aac, &pcm)?,
                audio,
                next_chunk: 0,
            })
        }
        None => None,
    };

    unsafe { writer.BeginWriting() }
        .map_err(|error| format!("Could not begin the MP4: {error}"))?;
    video.write_gop(&writer, &first_gop, &mut audio)?;
    drop(first_gop);
    for index in 1..snapshot.segments.len() {
        video.write_gop(&writer, &read_gop(index)?, &mut audio)?;
    }
    if let Some(audio) = &mut audio {
        audio.write_until(&writer, i64::MAX)?;
    }
    let written = Instant::now();
    unsafe { writer.Finalize() }.map_err(|error| format!("Could not finish the MP4: {error}"))?;
    drop(writer);

    let finished = Instant::now();
    let (samples_written, media_duration_ms) =
        read_track(&partial, MF_SOURCE_READER_FIRST_VIDEO_STREAM)?;
    if samples_written != video.samples {
        return Err(format!(
            "The MP4 has {samples_written} images but {} were written",
            video.samples
        ));
    }
    if video.visible_samples == 0 {
        return Err("The requested interval has no images".to_owned());
    }
    let audio_samples = match audio {
        Some(_) => read_track(&partial, MF_SOURCE_READER_FIRST_AUDIO_STREAM)?.0,
        None => 0,
    };

    // The clip starts between two keyframes. The player decodes from the first
    // one and an edit list hides the images before the requested start.
    let hidden_100ns = (visible_100ns.start - first_pts_100ns).max(0) as u64;
    let duration_100ns = (visible_100ns.end - visible_100ns.start) as u64;
    let duration_ms =
        crate::mp4_edit_list::trim_presentation_range(&partial, hidden_100ns, duration_100ns)?;
    if duration_ms == 0 || duration_ms > media_duration_ms {
        return Err("The clip could not be trimmed to the requested interval".to_owned());
    }

    let bytes_written = fs::metadata(&partial)
        .map_err(|error| format!("Could not inspect the MP4: {error}"))?
        .len();
    fs::rename(&partial, output_path)
        .map_err(|error| format!("Could not give the clip its final name: {error}"))?;
    tracing::info!(
        write_ms = (written - started).as_millis() as u64,
        finish_ms = (finished - written).as_millis() as u64,
        check_ms = finished.elapsed().as_millis() as u64,
        "Clip written"
    );
    Ok(RemuxReport {
        output_path: output_path.to_path_buf(),
        bytes_written,
        samples_written,
        presented_samples: video.visible_samples,
        max_visible_frame_gap_100ns: video.longest_gap_100ns as u64,
        duration_ms,
        audio_samples,
    })
}

pub fn remux_snapshot(
    snapshot: &BufferSnapshot,
    system_audio: Option<&AudioSnapshot>,
    microphone_audio: Option<&AudioSnapshot>,
    output_path: &Path,
    system_gain_percent: u8,
    microphone_gain_percent: u8,
) -> Result<RemuxReport, String> {
    let audio = mix_audio_snapshots(
        system_audio,
        microphone_audio,
        system_gain_percent,
        microphone_gain_percent,
    )?;
    write_clip(snapshot, audio.as_ref(), output_path)
}
#[cfg(test)]
mod audio_mix_tests {
    use super::{limit_peaks, mix_audio_snapshots};
    use clipzy_core::{AudioChunk, AudioSnapshot};

    fn snapshot(start: i64, value: f32) -> AudioSnapshot {
        AudioSnapshot {
            requested_start_100ns: start,
            requested_end_100ns: start + 100_000,
            timeline_generation: 7,
            chunks: vec![AudioChunk::new(start, vec![value; 960]).unwrap()],
        }
    }

    #[test]
    fn mixes_sources_into_one_gain_adjusted_stream() {
        let system = snapshot(1_000_000, 0.2);
        let microphone = snapshot(1_000_000, 0.3);
        let mixed = mix_audio_snapshots(Some(&system), Some(&microphone), 50, 100)
            .unwrap()
            .unwrap();
        assert_eq!(mixed.chunks.len(), 1);
        assert_eq!(mixed.sample_frames(), 480);
        assert!((mixed.chunks[0].samples[0] - 0.4).abs() < 0.0001);
    }

    fn stereo_sine(amplitude: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|frame| {
                let phase = std::f32::consts::TAU * 440.0 * frame as f32 / 48_000.0;
                [amplitude * phase.sin(); 2]
            })
            .collect()
    }

    #[test]
    fn limiter_leaves_audio_below_full_scale_untouched() {
        let mut blocks = vec![stereo_sine(1.0, 1_000), stereo_sine(0.5, 300)];
        let original = blocks.clone();
        limit_peaks(&mut blocks, 1_000);
        assert_eq!(blocks, original);
    }

    #[test]
    fn limiter_scales_a_loud_tone_without_bending_its_shape() {
        let original = stereo_sine(1.15, 48_000);
        let mut blocks: Vec<Vec<f32>> = original.chunks(2_000).map(<[f32]>::to_vec).collect();
        limit_peaks(&mut blocks, 1_000);
        let limited = blocks.concat();

        assert!(limited.iter().all(|sample| sample.abs() <= 1.0));
        // Residual after removing the best-fitting scaled copy of the input.
        let (start, end) = (9_600, 86_400);
        let (input, output) = (&original[start..end], &limited[start..end]);
        let dot = |a: &[f32], b: &[f32]| -> f64 {
            a.iter()
                .zip(b)
                .map(|(x, y)| f64::from(*x) * f64::from(*y))
                .sum()
        };
        let scale = dot(input, output) / dot(input, input);
        let residual: f64 = input
            .iter()
            .zip(output)
            .map(|(x, y)| (f64::from(*y) - scale * f64::from(*x)).powi(2))
            .sum();
        let distortion = (residual / dot(output, output)).sqrt();
        assert!(distortion < 0.01, "distortion was {distortion}");
        assert!(scale > 0.85, "scale was {scale}");
    }

    #[test]
    fn limiter_handles_isolated_peaks_at_the_edges_and_recovers() {
        let frames = 48_000;
        let mut samples = vec![0.5_f32; frames * 2];
        for frame in [0, 1_000, frames - 1] {
            samples[frame * 2] = -2.0;
        }
        let mut blocks: Vec<Vec<f32>> = samples.chunks(1_400).map(<[f32]>::to_vec).collect();
        limit_peaks(&mut blocks, 700);
        let limited = blocks.concat();
        assert!(limited.iter().all(|sample| sample.abs() <= 1.0));
        assert!((limited[0] + 1.0).abs() < 0.001);
        // Both channels share the gain, and the volume returns to normal.
        assert!((limited[1] - 0.25).abs() < 0.001);
        assert!(limited[40_000 * 2] > 0.499);
        assert!(
            limited
                .as_chunks::<2>()
                .0
                .iter()
                .map(|frame| frame[1])
                .collect::<Vec<_>>()
                .windows(2)
                .all(|pair| (pair[1] - pair[0]).abs() < 0.01)
        );
    }

    #[test]
    fn zero_gain_mutes_only_the_selected_source() {
        let system = snapshot(1_000_000, 0.2);
        let microphone = snapshot(1_000_000, 0.3);
        let mixed = mix_audio_snapshots(Some(&system), Some(&microphone), 0, 100)
            .unwrap()
            .unwrap();
        assert!((mixed.chunks[0].samples[0] - 0.3).abs() < 0.0001);
    }

    #[test]
    fn thirty_seconds_of_short_source_chunks_are_batched_into_sixty_contiguous_blocks() {
        let start = 10_000_000i64;
        let mut system_chunks = Vec::with_capacity(3_000);
        let mut microphone_chunks = Vec::with_capacity(3_000);
        for index in 0..3_000i64 {
            let timestamp = start + index * 100_000; // 10 ms per source chunk.
            system_chunks.push(AudioChunk::new(timestamp, vec![0.2; 960]).unwrap());
            microphone_chunks.push(AudioChunk::new(timestamp, vec![0.3; 960]).unwrap());
        }
        let system = AudioSnapshot {
            requested_start_100ns: start,
            requested_end_100ns: start + 300_000_000,
            timeline_generation: 7,
            chunks: system_chunks,
        };
        let microphone = AudioSnapshot {
            requested_start_100ns: start,
            requested_end_100ns: start + 300_000_000,
            timeline_generation: 7,
            chunks: microphone_chunks,
        };

        let mixed = mix_audio_snapshots(Some(&system), Some(&microphone), 80, 100)
            .unwrap()
            .unwrap();

        assert_eq!(mixed.chunks.len(), 60);
        assert_eq!(mixed.sample_frames(), 1_440_000);
        assert_eq!(mixed.chunks[0].frame_count(), 24_000);
        assert_eq!(mixed.chunks[59].frame_count(), 24_000);
        assert_eq!(mixed.chunks[0].start_100ns, start);
        assert_eq!(mixed.chunks[1].start_100ns, start + 5_000_000);
        assert_eq!(mixed.chunks[59].start_100ns, start + 295_000_000);
        assert!((mixed.chunks[0].samples[0] - 0.46).abs() < 0.0001);
    }
}
