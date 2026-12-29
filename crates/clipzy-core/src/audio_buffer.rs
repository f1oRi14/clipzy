//! Bounded, timestamped PCM audio storage shared by the Windows capture adapter
//! and replay-save pipeline.
//!
//! Audio timestamps use the same absolute 100-nanosecond QPC time base as
//! Windows Graphics Capture's `SystemRelativeTime`. Samples are normalized to
//! 48 kHz, stereo, interleaved `f32` before entering this buffer. Device capture,
//! resampling, AAC encoding, and MP4 muxing live in the Windows adapter.

use std::collections::VecDeque;

const HNS_PER_SECOND: u128 = 10_000_000;
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
const BYTES_PER_SAMPLE: usize = std::mem::size_of::<f32>();

#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Absolute QPC timestamp of the first audio frame, in 100-ns units.
    pub start_100ns: i64,
    /// Interleaved stereo samples normalized to 48 kHz.
    pub samples: Vec<f32>,
}

impl AudioChunk {
    pub fn new(start_100ns: i64, samples: Vec<f32>) -> Result<Self, AudioBufferError> {
        if start_100ns < 0 {
            return Err(AudioBufferError::InvalidTimestamp);
        }
        if samples.is_empty() || !samples.len().is_multiple_of(AUDIO_CHANNELS) {
            return Err(AudioBufferError::InvalidSampleCount);
        }
        Ok(Self {
            start_100ns,
            samples,
        })
    }

    pub fn frame_count(&self) -> usize {
        self.samples.len() / AUDIO_CHANNELS
    }

    pub fn duration_100ns(&self) -> u64 {
        frames_to_100ns(self.frame_count())
    }

    pub fn end_100ns(&self) -> i64 {
        self.start_100ns
            .saturating_add(self.duration_100ns().min(i64::MAX as u64) as i64)
    }

    fn byte_len(&self) -> usize {
        self.samples.len().saturating_mul(BYTES_PER_SAMPLE)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioSnapshot {
    pub requested_start_100ns: i64,
    pub requested_end_100ns: i64,
    pub timeline_generation: u64,
    pub chunks: Vec<AudioChunk>,
}

impl AudioSnapshot {
    pub fn sample_frames(&self) -> usize {
        self.chunks.iter().map(AudioChunk::frame_count).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// The sound between two moments, or `None` if there is none.
    pub fn part(&self, start_100ns: i64, end_100ns: i64) -> Option<Self> {
        let chunks = chunks_in_range(&self.chunks, start_100ns, end_100ns);
        (!chunks.is_empty()).then_some(Self {
            requested_start_100ns: start_100ns,
            requested_end_100ns: end_100ns,
            timeline_generation: self.timeline_generation,
            chunks,
        })
    }
}

fn chunks_in_range<'a>(
    chunks: impl IntoIterator<Item = &'a AudioChunk>,
    start_100ns: i64,
    end_100ns: i64,
) -> Vec<AudioChunk> {
    let mut selected = Vec::new();
    for chunk in chunks {
        let overlap_start = chunk.start_100ns.max(start_100ns);
        let overlap_end = chunk.end_100ns().min(end_100ns);
        if overlap_end <= overlap_start {
            continue;
        }

        // Round the start up and the end down to sample boundaries. This never
        // emits samples outside the requested presentation interval.
        let first_frame =
            hns_to_frames_ceil((overlap_start - chunk.start_100ns) as u64).min(chunk.frame_count());
        let end_frame =
            hns_to_frames_floor((overlap_end - chunk.start_100ns) as u64).min(chunk.frame_count());
        if end_frame <= first_frame {
            continue;
        }

        selected.push(AudioChunk {
            start_100ns: chunk
                .start_100ns
                .saturating_add(frames_to_100ns(first_frame) as i64),
            samples: chunk.samples[first_frame * AUDIO_CHANNELS..end_frame * AUDIO_CHANNELS]
                .to_vec(),
        });
    }
    selected
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBufferError {
    InvalidTimestamp,
    InvalidSampleCount,
    NonMonotonicTimestamp,
    ChunkTooLarge,
    InvalidRange,
    NoAudioInRange,
}

impl std::fmt::Display for AudioBufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidTimestamp => "audio timestamp must be non-negative",
            Self::InvalidSampleCount => "audio chunk must contain complete stereo frames",
            Self::NonMonotonicTimestamp => "audio chunks must be monotonic and non-overlapping",
            Self::ChunkTooLarge => "audio chunk exceeds the configured buffer byte limit",
            Self::InvalidRange => "audio snapshot range is invalid",
            Self::NoAudioInRange => "no buffered audio overlaps the requested range",
        };
        f.write_str(message)
    }
}

impl std::error::Error for AudioBufferError {}

/// A bounded rolling buffer for one audio source (system output OR microphone).
///
/// Keep separate instances for the two sources so their timestamps, device
/// discontinuities, and future gain controls remain independent.
#[derive(Debug, Clone)]
pub struct AudioBuffer {
    chunks: VecDeque<AudioChunk>,
    retention_100ns: u64,
    max_bytes: usize,
    current_bytes: usize,
    timeline_generation: u64,
    latest_end_100ns: Option<i64>,
}

impl AudioBuffer {
    pub fn new(retention_ms: u64, max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            retention_100ns: retention_ms.saturating_mul(10_000),
            max_bytes,
            current_bytes: 0,
            timeline_generation: 0,
            latest_end_100ns: None,
        }
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn timeline_generation(&self) -> u64 {
        self.timeline_generation
    }

    pub fn latest_end_100ns(&self) -> Option<i64> {
        self.latest_end_100ns
    }

    pub fn push(&mut self, mut chunk: AudioChunk) -> Result<(), AudioBufferError> {
        if let Some(previous_end) = self.latest_end_100ns
            && chunk.start_100ns < previous_end
        {
            // The clock of an audio device drifts away from the one of Windows,
            // so a packet can start slightly before the previous one ended. Keep
            // the part that is new.
            let overlap_100ns = (previous_end - chunk.start_100ns) as u64;
            let trim_frames = hns_to_frames_ceil(overlap_100ns).min(chunk.frame_count());
            if trim_frames >= chunk.frame_count() {
                return Err(AudioBufferError::NonMonotonicTimestamp);
            }
            let trim_samples = trim_frames * AUDIO_CHANNELS;
            chunk.samples.drain(..trim_samples);
            chunk.start_100ns = chunk
                .start_100ns
                .saturating_add(frames_to_100ns(trim_frames) as i64);
            if chunk.start_100ns < previous_end {
                // One extra frame is safer than retaining duplicate audio.
                chunk.samples.drain(..AUDIO_CHANNELS);
                chunk.start_100ns = chunk.start_100ns.saturating_add(frames_to_100ns(1) as i64);
            }
            if chunk.samples.is_empty() {
                return Err(AudioBufferError::NonMonotonicTimestamp);
            }
        }
        let byte_len = chunk.byte_len();
        if byte_len > self.max_bytes {
            return Err(AudioBufferError::ChunkTooLarge);
        }

        self.latest_end_100ns = Some(chunk.end_100ns());
        self.current_bytes = self.current_bytes.saturating_add(byte_len);
        self.chunks.push_back(chunk);
        self.trim_to_limits();
        Ok(())
    }

    pub fn snapshot_range(
        &self,
        requested_start_100ns: i64,
        requested_end_100ns: i64,
    ) -> Result<AudioSnapshot, AudioBufferError> {
        if requested_start_100ns < 0 || requested_end_100ns <= requested_start_100ns {
            return Err(AudioBufferError::InvalidRange);
        }

        let selected = chunks_in_range(&self.chunks, requested_start_100ns, requested_end_100ns);
        if selected.is_empty() {
            return Err(AudioBufferError::NoAudioInRange);
        }

        Ok(AudioSnapshot {
            requested_start_100ns,
            requested_end_100ns,
            timeline_generation: self.timeline_generation,
            chunks: selected,
        })
    }

    /// Invalidates the current capture timeline and releases all retained PCM.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.current_bytes = 0;
        self.latest_end_100ns = None;
        self.timeline_generation = self.timeline_generation.wrapping_add(1);
    }

    fn trim_to_limits(&mut self) {
        let Some(latest_end) = self.latest_end_100ns else {
            return;
        };
        let cutoff = latest_end.saturating_sub(self.retention_100ns.min(i64::MAX as u64) as i64);

        while self
            .chunks
            .front()
            .is_some_and(|chunk| chunk.end_100ns() <= cutoff)
        {
            if let Some(removed) = self.chunks.pop_front() {
                self.current_bytes = self.current_bytes.saturating_sub(removed.byte_len());
            }
        }

        if let Some(front) = self.chunks.front_mut()
            && front.start_100ns < cutoff
            && front.end_100ns() > cutoff
        {
            let remove_frames =
                hns_to_frames_ceil((cutoff - front.start_100ns) as u64).min(front.frame_count());
            if remove_frames > 0 {
                let remove_samples = remove_frames * AUDIO_CHANNELS;
                front.samples.drain(..remove_samples);
                front.start_100ns = front
                    .start_100ns
                    .saturating_add(frames_to_100ns(remove_frames) as i64);
                self.current_bytes = self
                    .current_bytes
                    .saturating_sub(remove_samples.saturating_mul(BYTES_PER_SAMPLE));
            }
        }

        while self.current_bytes > self.max_bytes {
            let Some(removed) = self.chunks.pop_front() else {
                break;
            };
            self.current_bytes = self.current_bytes.saturating_sub(removed.byte_len());
        }
    }
}

fn frames_to_100ns(frames: usize) -> u64 {
    ((frames as u128).saturating_mul(HNS_PER_SECOND) / u128::from(AUDIO_SAMPLE_RATE_HZ))
        .min(u128::from(u64::MAX)) as u64
}

fn hns_to_frames_floor(hns: u64) -> usize {
    ((u128::from(hns).saturating_mul(u128::from(AUDIO_SAMPLE_RATE_HZ))) / HNS_PER_SECOND)
        .min(usize::MAX as u128) as usize
}

fn hns_to_frames_ceil(hns: u64) -> usize {
    let numerator = u128::from(hns).saturating_mul(u128::from(AUDIO_SAMPLE_RATE_HZ));
    numerator.div_ceil(HNS_PER_SECOND).min(usize::MAX as u128) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_normalize::{PcmFormat, StreamingAudioNormalizer};

    fn chunk(start_ms: i64, frames: usize) -> AudioChunk {
        AudioChunk::new(start_ms * 10_000, vec![0.25; frames * AUDIO_CHANNELS]).unwrap()
    }

    #[test]
    fn rejects_incomplete_stereo_frames() {
        assert_eq!(
            AudioChunk::new(0, vec![0.0, 0.0, 0.0]),
            Err(AudioBufferError::InvalidSampleCount)
        );
    }

    #[test]
    fn rejects_audio_that_is_already_stored() {
        let mut buffer = AudioBuffer::new(2_000, 1_000_000);
        buffer.push(chunk(0, 960)).unwrap();
        assert_eq!(
            buffer.push(chunk(5, 480)),
            Err(AudioBufferError::NonMonotonicTimestamp)
        );
    }

    #[test]
    fn trims_the_repeated_part_at_sample_boundaries() {
        let mut buffer = AudioBuffer::new(2_000, 1_000_000);
        buffer.push(chunk(0, 480)).unwrap();
        // 9.5 ms: the first 24 frames (0.5 ms at 48 kHz) overlap
        // the previous 10 ms chunk and must be trimmed exactly once.
        let overlapping = AudioChunk::new(95_000, vec![0.5; 480 * AUDIO_CHANNELS]).unwrap();
        buffer.push(overlapping).unwrap();
        let second = buffer.chunks.back().unwrap();
        assert_eq!(second.frame_count(), 456);
        assert_eq!(second.start_100ns, 100_000);
    }

    #[test]
    fn a_drifting_device_clock_loses_no_packets() {
        let format = PcmFormat {
            format_tag: 3,
            channels: 2,
            sample_rate_hz: AUDIO_SAMPLE_RATE_HZ,
            block_align: 8,
            bits_per_sample: 32,
            extra_data: Vec::new(),
        };
        // Time between packets of 10 ms: a fast device, and a slow one.
        for interval_100ns in [99_990, 100_010] {
            let mut normalizer = StreamingAudioNormalizer::new(AUDIO_SAMPLE_RATE_HZ).unwrap();
            let mut buffer = AudioBuffer::new(120_000, 64 * 1024 * 1024);
            for packet in 0..10_000 {
                let start = packet * interval_100ns;
                let audio = normalizer
                    .push_packet(&format, start, 480, &[], true, false)
                    .unwrap()
                    .unwrap();
                buffer
                    .push(AudioChunk::new(audio.start_100ns as i64, audio.samples).unwrap())
                    .unwrap();
            }
            let longest_gap = buffer
                .chunks
                .iter()
                .zip(buffer.chunks.iter().skip(1))
                .map(|(chunk, next)| next.start_100ns - chunk.end_100ns())
                .max()
                .unwrap();
            assert!(longest_gap < 21_000, "{interval_100ns}: {longest_gap}");
        }
    }

    #[test]
    fn retention_removes_expired_chunks_and_trims_the_oldest_partial_chunk() {
        let mut buffer = AudioBuffer::new(1_000, 1_000_000);
        buffer.push(chunk(0, 48_000)).unwrap();
        buffer.push(chunk(1_000, 480)).unwrap();

        let oldest = buffer.chunks.front().unwrap();
        assert_eq!(oldest.start_100ns, 10 * 10_000);
        assert_eq!(oldest.frame_count(), 47_520);
        assert!(buffer.current_bytes() <= 1_000_000);
    }

    #[test]
    fn snapshot_clips_chunks_to_the_requested_sample_window() {
        let mut buffer = AudioBuffer::new(2_000, 1_000_000);
        buffer.push(chunk(0, 48_000)).unwrap();

        let snapshot = buffer.snapshot_range(250 * 10_000, 750 * 10_000).unwrap();

        assert_eq!(snapshot.chunks.len(), 1);
        assert_eq!(snapshot.sample_frames(), 24_000);
        assert!(snapshot.chunks[0].start_100ns >= 250 * 10_000);
        assert!(snapshot.chunks[0].end_100ns() <= 750 * 10_000);

        let part = snapshot.part(500 * 10_000, 750 * 10_000).unwrap();
        assert_eq!(part.requested_start_100ns, 500 * 10_000);
        assert_eq!(part.sample_frames(), 12_000);
        assert!(snapshot.part(750 * 10_000, 900 * 10_000).is_none());
    }

    #[test]
    fn byte_limit_discards_oldest_audio_without_exceeding_budget() {
        let mut buffer = AudioBuffer::new(10_000, 24_000 * 2 * 4);
        buffer.push(chunk(0, 24_000)).unwrap();
        buffer.push(chunk(500, 24_000)).unwrap();
        assert!(buffer.current_bytes() <= 24_000 * 2 * 4);
        assert_eq!(buffer.len(), 1);
    }

    #[test]
    fn clear_advances_generation_and_releases_audio() {
        let mut buffer = AudioBuffer::new(2_000, 1_000_000);
        buffer.push(chunk(0, 480)).unwrap();
        let generation = buffer.timeline_generation();
        buffer.clear();
        assert_eq!(buffer.timeline_generation(), generation + 1);
        assert!(buffer.is_empty());
        assert_eq!(buffer.current_bytes(), 0);
    }
}
