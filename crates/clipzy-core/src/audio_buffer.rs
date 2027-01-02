//! The sound of the last minutes, with the time of each part.
//!
//! It is always 48 kHz stereo and uses the same Windows clock as the video.

use std::{collections::VecDeque, ops::Range};

const HNS_PER_SECOND: u128 = 10_000_000;
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
const BYTES_PER_SAMPLE: usize = std::mem::size_of::<i16>();
/// The buffer grows by this much sound.
const GROWTH_SAMPLES: usize = 5 * AUDIO_SAMPLE_RATE_HZ as usize * AUDIO_CHANNELS;

#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Time of the first sample on the Windows clock, in units of 100 ns.
    pub start_100ns: i64,
    /// Left and right samples in turns, at 48 kHz.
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
        end_of_chunk(self.start_100ns, self.frame_count())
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
        let chunks: Vec<AudioChunk> = self
            .chunks
            .iter()
            .filter_map(|chunk| {
                let frames = frames_in_range(
                    chunk.start_100ns,
                    chunk.frame_count(),
                    start_100ns,
                    end_100ns,
                )?;
                Some(AudioChunk {
                    start_100ns: end_of_chunk(chunk.start_100ns, frames.start),
                    samples: chunk.samples
                        [frames.start * AUDIO_CHANNELS..frames.end * AUDIO_CHANNELS]
                        .to_vec(),
                })
            })
            .collect();
        (!chunks.is_empty()).then_some(Self {
            requested_start_100ns: start_100ns,
            requested_end_100ns: end_100ns,
            timeline_generation: self.timeline_generation,
            chunks,
        })
    }
}

/// The frames of a chunk that are inside the requested time, if any.
fn frames_in_range(
    chunk_start_100ns: i64,
    frame_count: usize,
    start_100ns: i64,
    end_100ns: i64,
) -> Option<Range<usize>> {
    let overlap_start = chunk_start_100ns.max(start_100ns);
    let overlap_end = end_of_chunk(chunk_start_100ns, frame_count).min(end_100ns);
    if overlap_end <= overlap_start {
        return None;
    }
    // Rounded to whole samples inside the requested time.
    let first = hns_to_frames_ceil((overlap_start - chunk_start_100ns) as u64).min(frame_count);
    let end = hns_to_frames_floor((overlap_end - chunk_start_100ns) as u64).min(frame_count);
    (end > first).then_some(first..end)
}

fn end_of_chunk(start_100ns: i64, frame_count: usize) -> i64 {
    start_100ns.saturating_add(frames_to_100ns(frame_count).min(i64::MAX as u64) as i64)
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

/// A packet whose samples are in the block that all of them share.
#[derive(Debug, Clone, Copy)]
struct StoredChunk {
    start_100ns: i64,
    frame_count: usize,
    /// The loudest value that the samples can have. Zero means silence, which has no
    /// samples in the block.
    peak: f32,
}

impl StoredChunk {
    fn end_100ns(&self) -> i64 {
        end_of_chunk(self.start_100ns, self.frame_count)
    }

    fn stored_samples(&self) -> usize {
        if self.peak > 0.0 {
            self.frame_count * AUDIO_CHANNELS
        } else {
            0
        }
    }
}

/// The sound of one source: the PC or the microphone.
///
/// Samples take two bytes, like in the clip. Louder ones than the maximum, which the
/// mix turns down later, keep their value through the peak of their packet.
#[derive(Debug, Clone)]
pub struct AudioBuffer {
    chunks: VecDeque<StoredChunk>,
    samples: VecDeque<i16>,
    retention_100ns: u64,
    max_bytes: usize,
    timeline_generation: u64,
    latest_end_100ns: Option<i64>,
}

impl AudioBuffer {
    pub fn new(retention_ms: u64, max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            samples: VecDeque::new(),
            retention_100ns: retention_ms.saturating_mul(10_000),
            max_bytes,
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
        self.samples.len() * BYTES_PER_SAMPLE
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
        if chunk.samples.len() * BYTES_PER_SAMPLE > self.max_bytes {
            return Err(AudioBufferError::ChunkTooLarge);
        }

        self.latest_end_100ns = Some(chunk.end_100ns());
        self.store(&chunk);
        self.trim_to_limits();
        Ok(())
    }

    fn store(&mut self, chunk: &AudioChunk) {
        let loudest = chunk
            .samples
            .iter()
            .filter(|sample| sample.is_finite())
            .fold(0.0_f32, |loudest, sample| loudest.max(sample.abs()));
        let peak = if loudest > 0.0 { loudest.max(1.0) } else { 0.0 };
        if peak > 0.0 {
            if self.samples.capacity() - self.samples.len() < chunk.samples.len() {
                self.samples
                    .reserve_exact(chunk.samples.len().max(GROWTH_SAMPLES));
            }
            let scale = f32::from(i16::MAX) / peak;
            self.samples.extend(chunk.samples.iter().map(|sample| {
                let sample = if sample.is_finite() { *sample } else { 0.0 };
                (sample * scale).round() as i16
            }));
        }
        self.chunks.push_back(StoredChunk {
            start_100ns: chunk.start_100ns,
            frame_count: chunk.frame_count(),
            peak,
        });
    }

    fn load(&self, chunk: &StoredChunk, first_sample: usize, frames: Range<usize>) -> AudioChunk {
        let range = frames.start * AUDIO_CHANNELS..frames.end * AUDIO_CHANNELS;
        let samples = if chunk.peak > 0.0 {
            let scale = chunk.peak / f32::from(i16::MAX);
            self.samples
                .range(first_sample + range.start..first_sample + range.end)
                .map(|sample| f32::from(*sample) * scale)
                .collect()
        } else {
            vec![0.0; range.len()]
        };
        AudioChunk {
            start_100ns: end_of_chunk(chunk.start_100ns, frames.start),
            samples,
        }
    }

    pub fn snapshot_range(
        &self,
        requested_start_100ns: i64,
        requested_end_100ns: i64,
    ) -> Result<AudioSnapshot, AudioBufferError> {
        if requested_start_100ns < 0 || requested_end_100ns <= requested_start_100ns {
            return Err(AudioBufferError::InvalidRange);
        }

        let mut first_sample = 0;
        let mut selected = Vec::new();
        for chunk in &self.chunks {
            if let Some(frames) = frames_in_range(
                chunk.start_100ns,
                chunk.frame_count,
                requested_start_100ns,
                requested_end_100ns,
            ) {
                selected.push(self.load(chunk, first_sample, frames));
            }
            first_sample += chunk.stored_samples();
        }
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

    /// Empties the buffer and starts a new timeline.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.samples.clear();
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
            self.remove_oldest();
        }
        while self.current_bytes() > self.max_bytes {
            self.remove_oldest();
        }
    }

    fn remove_oldest(&mut self) {
        if let Some(removed) = self.chunks.pop_front() {
            self.samples.drain(..removed.stored_samples());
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
        assert_eq!(second.frame_count, 456);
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
    fn old_sound_is_removed() {
        let mut buffer = AudioBuffer::new(1_000, 1_000_000);
        buffer.push(chunk(0, 48_000)).unwrap();
        buffer.push(chunk(1_000, 480)).unwrap();

        // The first second still has sound that is needed.
        assert_eq!(buffer.chunks.front().unwrap().start_100ns, 0);
        buffer.push(chunk(2_000, 480)).unwrap();
        assert_eq!(buffer.chunks.front().unwrap().start_100ns, 20_000_000);
        assert_eq!(buffer.current_bytes(), 480 * 2 * 2);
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
        let mut buffer = AudioBuffer::new(10_000, 24_000 * 2 * 2);
        buffer.push(chunk(0, 24_000)).unwrap();
        buffer.push(chunk(500, 24_000)).unwrap();
        assert!(buffer.current_bytes() <= 24_000 * 2 * 2);
        assert_eq!(buffer.len(), 1);
    }

    #[test]
    fn stored_sound_keeps_its_value() {
        let mut buffer = AudioBuffer::new(2_000, 1_000_000);
        let quiet = vec![0.1, -0.2, 1.0, -1.0];
        let loud = vec![1.6, -0.4, f32::NAN, 0.0];
        for (index, samples) in [quiet.clone(), vec![0.0; 4], loud].into_iter().enumerate() {
            buffer
                .push(AudioChunk::new(index as i64 * 10_000, samples).unwrap())
                .unwrap();
        }
        // Silence takes no room.
        assert_eq!(buffer.current_bytes(), 8 * 2);
        let sound = buffer.snapshot_range(0, 30_000).unwrap();
        let expected = [quiet, vec![0.0; 4], vec![1.6, -0.4, 0.0, 0.0]];
        for (chunk, expected) in sound.chunks.iter().zip(expected) {
            for (actual, expected) in chunk.samples.iter().zip(expected) {
                assert!(
                    (actual - expected).abs() < 1.0 / 32_767.0,
                    "{actual} {expected}"
                );
            }
        }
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
