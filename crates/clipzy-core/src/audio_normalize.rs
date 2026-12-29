//! Platform-independent conversion of WASAPI endpoint PCM packets to clipzy's
//! canonical 48 kHz, stereo, interleaved f32 representation.

use crate::audio_buffer::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ};

const PCM_FORMAT_TAG: u16 = 0x0001;
const IEEE_FLOAT_FORMAT_TAG: u16 = 0x0003;
const EXTENSIBLE_FORMAT_TAG: u16 = 0xFFFE;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmFormat {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate_hz: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub extra_data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedAudio {
    /// QPC-aligned start timestamp in 100-nanosecond units.
    pub start_100ns: u64,
    /// Interleaved stereo f32 samples at 48 kHz.
    pub samples: Vec<f32>,
}

impl NormalizedAudio {
    pub fn frame_count(&self) -> usize {
        self.samples.len() / AUDIO_CHANNELS
    }
}

/// Stateful streaming normalizer. Keep one instance per WASAPI source for the
/// lifetime of that capture stream so resampling phase and edge samples survive
/// packet boundaries.
#[derive(Debug, Clone)]
pub struct StreamingAudioNormalizer {
    sample_rate_hz: u32,
    timeline_origin_100ns: Option<u64>,
    expected_next_qpc_100ns: Option<i128>,
    total_input_frames: u64,
    next_output_frame: u64,
    buffer_base_frame: u64,
    buffered: Vec<[f32; 2]>,
    reset_pending: bool,
}

impl StreamingAudioNormalizer {
    pub fn new(sample_rate_hz: u32) -> Result<Self, AudioNormalizeError> {
        if !(8_000..=384_000).contains(&sample_rate_hz) {
            return Err(AudioNormalizeError::InvalidSampleRate);
        }
        Ok(Self {
            sample_rate_hz,
            timeline_origin_100ns: None,
            expected_next_qpc_100ns: None,
            total_input_frames: 0,
            next_output_frame: 0,
            buffer_base_frame: 0,
            buffered: Vec::new(),
            reset_pending: false,
        })
    }

    /// Decode and append one endpoint packet, emitting only samples for which
    /// both interpolation endpoints are available. The final input frame is
    /// retained and paired with the first frame of the next packet.
    pub fn push_packet(
        &mut self,
        format: &PcmFormat,
        start_100ns: u64,
        frame_count: u32,
        data: &[u8],
        silent: bool,
        discontinuity: bool,
    ) -> Result<Option<NormalizedAudio>, AudioNormalizeError> {
        let decoded = decode_packet(format, frame_count, data, silent)?;
        if format.sample_rate_hz != self.sample_rate_hz {
            return Err(AudioNormalizeError::InvalidFormat);
        }

        let packet_start = i128::from(start_100ns);
        let timestamp_jump = self
            .expected_next_qpc_100ns
            .is_some_and(|expected| (packet_start - expected).abs() > 20_000);
        if self.timeline_origin_100ns.is_none()
            || self.reset_pending
            || discontinuity
            || timestamp_jump
        {
            self.reset(start_100ns);
        }

        let packet_frames = decoded.len() as u64;
        self.buffered.extend(decoded);
        self.total_input_frames = self.total_input_frames.saturating_add(packet_frames);
        self.expected_next_qpc_100ns = Some(
            i128::from(self.timeline_origin_100ns.unwrap_or(start_100ns))
                + i128::from(self.total_input_frames) * 10_000_000
                    / i128::from(self.sample_rate_hz),
        );

        let first_output_frame = self.next_output_frame;
        let mut samples = Vec::new();
        loop {
            let source_numerator =
                u128::from(self.next_output_frame) * u128::from(self.sample_rate_hz);
            let source_index = (source_numerator / u128::from(AUDIO_SAMPLE_RATE_HZ)) as u64;
            if source_index.saturating_add(1) >= self.total_input_frames {
                break;
            }
            let fraction = (source_numerator % u128::from(AUDIO_SAMPLE_RATE_HZ)) as f32
                / AUDIO_SAMPLE_RATE_HZ as f32;
            let first = self.sample_at(source_index)?;
            let second = self.sample_at(source_index + 1)?;
            for channel in 0..AUDIO_CHANNELS {
                samples.push(first[channel] + (second[channel] - first[channel]) * fraction);
            }
            self.next_output_frame = self.next_output_frame.saturating_add(1);
        }

        let consumed_source_index = ((u128::from(self.next_output_frame)
            * u128::from(self.sample_rate_hz))
            / u128::from(AUDIO_SAMPLE_RATE_HZ)) as u64;
        let discard_before = consumed_source_index.min(self.total_input_frames.saturating_sub(1));
        let discard_count = discard_before.saturating_sub(self.buffer_base_frame) as usize;
        if discard_count > 0 {
            self.buffered.drain(..discard_count);
            self.buffer_base_frame += discard_count as u64;
        }

        if samples.is_empty() {
            return Ok(None);
        }
        let origin = self.timeline_origin_100ns.unwrap_or(start_100ns);
        let output_start = u128::from(origin)
            + u128::from(first_output_frame) * 10_000_000u128 / u128::from(AUDIO_SAMPLE_RATE_HZ);
        Ok(Some(NormalizedAudio {
            start_100ns: output_start.min(u128::from(u64::MAX)) as u64,
            samples,
        }))
    }

    pub fn reset_on_next_packet(&mut self) {
        self.reset_pending = true;
    }

    fn sample_at(&self, absolute_frame: u64) -> Result<[f32; 2], AudioNormalizeError> {
        let index = absolute_frame
            .checked_sub(self.buffer_base_frame)
            .ok_or(AudioNormalizeError::InvalidPacketLength)? as usize;
        self.buffered
            .get(index)
            .copied()
            .ok_or(AudioNormalizeError::InvalidPacketLength)
    }

    fn reset(&mut self, start_100ns: u64) {
        self.timeline_origin_100ns = Some(start_100ns);
        self.expected_next_qpc_100ns = None;
        self.total_input_frames = 0;
        self.next_output_frame = 0;
        self.buffer_base_frame = 0;
        self.buffered.clear();
        self.reset_pending = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioNormalizeError {
    InvalidFormat,
    UnsupportedEncoding,
    UnsupportedChannelCount,
    InvalidPacketLength,
    InvalidSampleRate,
}

impl std::fmt::Display for AudioNormalizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidFormat => "invalid PCM/WAVE format description",
            Self::UnsupportedEncoding => "unsupported audio sample encoding or bit depth",
            Self::UnsupportedChannelCount => "audio channel count must be between one and eight",
            Self::InvalidPacketLength => "audio packet length does not match its frame count",
            Self::InvalidSampleRate => "audio sample rate is outside the supported range",
        };
        f.write_str(message)
    }
}

impl std::error::Error for AudioNormalizeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Pcm { valid_bits: u16 },
    Float,
}

impl PcmFormat {
    fn encoding(&self) -> Result<Encoding, AudioNormalizeError> {
        let (tag, valid_bits) = if self.format_tag == EXTENSIBLE_FORMAT_TAG {
            // WAVEFORMATEXTENSIBLE's extra data is: valid-bits (2), channel
            // mask (4), then the 16-byte SubFormat GUID.
            if self.extra_data.len() < 22 {
                return Err(AudioNormalizeError::InvalidFormat);
            }
            let subformat_data1 = u32::from_le_bytes(
                self.extra_data[6..10]
                    .try_into()
                    .map_err(|_| AudioNormalizeError::InvalidFormat)?,
            );
            let guid_tail = &self.extra_data[10..22];
            if guid_tail
                != [
                    0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
                ]
            {
                return Err(AudioNormalizeError::UnsupportedEncoding);
            }
            let valid = u16::from_le_bytes([self.extra_data[0], self.extra_data[1]]);
            (
                subformat_data1 as u16,
                if valid == 0 {
                    self.bits_per_sample
                } else {
                    valid
                },
            )
        } else {
            (self.format_tag, self.bits_per_sample)
        };

        match tag {
            PCM_FORMAT_TAG => Ok(Encoding::Pcm { valid_bits }),
            IEEE_FLOAT_FORMAT_TAG => Ok(Encoding::Float),
            _ => Err(AudioNormalizeError::UnsupportedEncoding),
        }
    }

    fn validate(&self) -> Result<Encoding, AudioNormalizeError> {
        if self.channels == 0 || self.block_align == 0 {
            return Err(AudioNormalizeError::InvalidFormat);
        }
        if self.channels > 8 {
            return Err(AudioNormalizeError::UnsupportedChannelCount);
        }
        if !(8_000..=384_000).contains(&self.sample_rate_hz) {
            return Err(AudioNormalizeError::InvalidSampleRate);
        }
        let bytes_per_sample = usize::from(self.bits_per_sample).div_ceil(8);
        if bytes_per_sample == 0
            || usize::from(self.block_align) < bytes_per_sample * usize::from(self.channels)
        {
            return Err(AudioNormalizeError::InvalidFormat);
        }
        let encoding = self.encoding()?;
        match encoding {
            Encoding::Pcm { valid_bits } => {
                if !matches!(self.bits_per_sample, 8 | 16 | 24 | 32)
                    || valid_bits == 0
                    || valid_bits > self.bits_per_sample
                {
                    return Err(AudioNormalizeError::UnsupportedEncoding);
                }
            }
            Encoding::Float if !matches!(self.bits_per_sample, 32 | 64) => {
                return Err(AudioNormalizeError::UnsupportedEncoding);
            }
            Encoding::Float => {}
        }
        Ok(encoding)
    }
}

/// Decode one raw endpoint packet, downmix to stereo, and resample to 48 kHz.
/// The timestamp is passed through untouched; packet sequencing/alignment stays
/// the responsibility of the capture timeline, not this sample converter.
pub fn normalize_packet(
    format: &PcmFormat,
    start_100ns: u64,
    frame_count: u32,
    data: &[u8],
    silent: bool,
) -> Result<NormalizedAudio, AudioNormalizeError> {
    let decoded = decode_packet(format, frame_count, data, silent)?;
    let frames = decoded.len();
    let output_frames = resampled_frame_count(frames, format.sample_rate_hz);
    let samples = resample_stereo(&decoded, frames, output_frames);
    Ok(NormalizedAudio {
        start_100ns,
        samples,
    })
}

fn decode_packet(
    format: &PcmFormat,
    frame_count: u32,
    data: &[u8],
    silent: bool,
) -> Result<Vec<[f32; 2]>, AudioNormalizeError> {
    let encoding = format.validate()?;
    let frames = frame_count as usize;
    let expected_len = frames
        .checked_mul(usize::from(format.block_align))
        .ok_or(AudioNormalizeError::InvalidPacketLength)?;
    if !silent && data.len() != expected_len {
        return Err(AudioNormalizeError::InvalidPacketLength);
    }

    let mut decoded = Vec::with_capacity(frames);
    if silent {
        decoded.resize(frames, [0.0; 2]);
    } else {
        let bytes_per_sample = usize::from(format.bits_per_sample).div_ceil(8);
        for frame in data.chunks_exact(usize::from(format.block_align)) {
            let mut channels = [0.0f32; 8];
            for (channel, sample) in channels
                .iter_mut()
                .take(usize::from(format.channels))
                .enumerate()
            {
                let offset = channel * bytes_per_sample;
                *sample = decode_sample(
                    &frame[offset..offset + bytes_per_sample],
                    format.bits_per_sample,
                    encoding,
                )?;
            }
            let (left, right) = downmix(&channels[..usize::from(format.channels)]);
            decoded.push([left, right]);
        }
    }
    Ok(decoded)
}

fn decode_sample(bytes: &[u8], bits: u16, encoding: Encoding) -> Result<f32, AudioNormalizeError> {
    let value = match encoding {
        Encoding::Float => match bits {
            32 => f32::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| AudioNormalizeError::InvalidPacketLength)?,
            ),
            64 => f64::from_le_bytes(
                bytes
                    .try_into()
                    .map_err(|_| AudioNormalizeError::InvalidPacketLength)?,
            ) as f32,
            _ => return Err(AudioNormalizeError::UnsupportedEncoding),
        },
        Encoding::Pcm { valid_bits } => {
            let shift = bits - valid_bits;
            let raw = match bits {
                8 => i64::from(bytes[0]) - 128,
                16 => i64::from(i16::from_le_bytes(
                    bytes
                        .try_into()
                        .map_err(|_| AudioNormalizeError::InvalidPacketLength)?,
                )),
                24 => {
                    let raw = i32::from(bytes[0])
                        | (i32::from(bytes[1]) << 8)
                        | (i32::from(bytes[2]) << 16);
                    i64::from((raw << 8) >> 8)
                }
                32 => i64::from(i32::from_le_bytes(
                    bytes
                        .try_into()
                        .map_err(|_| AudioNormalizeError::InvalidPacketLength)?,
                )),
                _ => return Err(AudioNormalizeError::UnsupportedEncoding),
            } >> shift;
            let scale = (1u64 << (valid_bits - 1)) as f32;
            raw as f32 / scale
        }
    };
    Ok(if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    })
}

fn downmix(channels: &[f32]) -> (f32, f32) {
    match channels {
        [mono] => (*mono, *mono),
        [left, right] => (*left, *right),
        // Conservative channel-index fallback for multichannel endpoint mixes:
        // L/R direct, center and surrounds distributed at -3 dB, LFE omitted.
        [left, right, center, lfe, rest @ ..] => {
            let mut l = *left + *center * 0.707;
            let mut r = *right + *center * 0.707;
            let _ = lfe;
            for (index, value) in rest.iter().enumerate() {
                if index % 2 == 0 {
                    l += *value * 0.5;
                } else {
                    r += *value * 0.5;
                }
            }
            (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0))
        }
        _ => (
            channels
                .iter()
                .step_by(2)
                .copied()
                .sum::<f32>()
                .clamp(-1.0, 1.0),
            channels
                .iter()
                .skip(1)
                .step_by(2)
                .copied()
                .sum::<f32>()
                .clamp(-1.0, 1.0),
        ),
    }
}

fn resampled_frame_count(input_frames: usize, input_rate: u32) -> usize {
    if input_frames == 0 {
        return 0;
    }
    ((input_frames as u128 * u128::from(AUDIO_SAMPLE_RATE_HZ) + u128::from(input_rate) / 2)
        / u128::from(input_rate))
    .min(usize::MAX as u128) as usize
}

fn resample_stereo(input: &[[f32; 2]], input_frames: usize, output_frames: usize) -> Vec<f32> {
    if output_frames == 0 || input_frames == 0 {
        return Vec::new();
    }
    if input_frames == output_frames {
        return input
            .iter()
            .flat_map(|frame| frame.iter().copied())
            .collect();
    }
    let mut output = Vec::with_capacity(output_frames * AUDIO_CHANNELS);
    for output_index in 0..output_frames {
        let source_position = output_index as f64 * input_frames as f64 / output_frames as f64;
        let first = (source_position.floor() as usize).min(input_frames - 1);
        let second = (first + 1).min(input_frames - 1);
        let fraction = (source_position - first as f64) as f32;
        for channel in 0..AUDIO_CHANNELS {
            let a = input[first][channel];
            let b = input[second][channel];
            output.push(a + (b - a) * fraction);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(bits: u16, channels: u16, rate: u32, tag: u16) -> PcmFormat {
        let bytes = bits.div_ceil(8);
        PcmFormat {
            format_tag: tag,
            channels,
            sample_rate_hz: rate,
            block_align: channels * bytes,
            bits_per_sample: bits,
            extra_data: Vec::new(),
        }
    }

    #[test]
    fn mono_48khz_pcm16_is_duplicated_to_stereo_and_timestamp_is_preserved() {
        let input = format(16, 1, 48_000, PCM_FORMAT_TAG);
        let data = [0x00, 0x40, 0x00, 0xC0]; // +0.5, -0.5
        let normalized = normalize_packet(&input, 123_456, 2, &data, false).unwrap();
        assert_eq!(normalized.start_100ns, 123_456);
        assert_eq!(normalized.samples.len(), 4);
        assert!((normalized.samples[0] - 0.5).abs() < 0.0001);
        assert_eq!(normalized.samples[0], normalized.samples[1]);
        assert_eq!(normalized.samples[2], normalized.samples[3]);
    }

    #[test]
    fn float32_stereo_48khz_is_passthrough() {
        let input = format(32, 2, 48_000, IEEE_FLOAT_FORMAT_TAG);
        let mut data = Vec::new();
        for sample in [0.25f32, -0.5, 0.75, -1.0] {
            data.extend_from_slice(&sample.to_le_bytes());
        }
        let normalized = normalize_packet(&input, 7, 2, &data, false).unwrap();
        assert_eq!(normalized.samples, vec![0.25, -0.5, 0.75, -1.0]);
        assert_eq!(normalized.start_100ns, 7);
    }

    #[test]
    fn extensible_float32_format_is_recognized() {
        let mut input = format(32, 2, 48_000, EXTENSIBLE_FORMAT_TAG);
        input.extra_data = vec![
            32, 0, 3, 0, 0, 0, // valid bits and stereo channel mask
            3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
        ];
        let data = [0.125f32, -0.25f32]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        let normalized = normalize_packet(&input, 42, 1, &data, false).unwrap();
        assert_eq!(normalized.samples, vec![0.125, -0.25]);
    }

    #[test]
    fn pcm24_signed_values_decode_correctly() {
        let input = format(24, 1, 48_000, PCM_FORMAT_TAG);
        let data = [0x00, 0x00, 0x40]; // +0.5
        let normalized = normalize_packet(&input, 0, 1, &data, false).unwrap();
        assert!((normalized.samples[0] - 0.5).abs() < 0.0001);
    }

    #[test]
    fn resamples_44100_to_48000_without_changing_timestamp() {
        let input = format(16, 1, 44_100, PCM_FORMAT_TAG);
        let data = vec![0u8; 441 * 2];
        let normalized = normalize_packet(&input, 99, 441, &data, false).unwrap();
        assert_eq!(normalized.frame_count(), 480);
        assert_eq!(normalized.start_100ns, 99);
    }

    #[test]
    fn streaming_resampler_is_continuous_across_packet_boundaries() {
        let input = format(16, 1, 44_100, PCM_FORMAT_TAG);
        let samples: Vec<i16> = (0..4_410)
            .map(|index| ((index as f32 * 0.037).sin() * 20_000.0) as i16)
            .collect();
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();

        let mut whole = StreamingAudioNormalizer::new(44_100).unwrap();
        let whole_output = whole
            .push_packet(
                &input,
                1_000_000,
                samples.len() as u32,
                &bytes,
                false,
                false,
            )
            .unwrap()
            .unwrap();

        let mut split = StreamingAudioNormalizer::new(44_100).unwrap();
        let split_at = 1_337usize;
        let first = split
            .push_packet(
                &input,
                1_000_000,
                split_at as u32,
                &bytes[..split_at * 2],
                false,
                false,
            )
            .unwrap();
        let second_start = 1_000_000 + (split_at as u64 * 10_000_000 / 44_100);
        let second = split
            .push_packet(
                &input,
                second_start,
                (samples.len() - split_at) as u32,
                &bytes[split_at * 2..],
                false,
                false,
            )
            .unwrap();
        let mut combined = Vec::new();
        if let Some(first) = first {
            combined.extend(first.samples);
        }
        if let Some(second) = second {
            combined.extend(second.samples);
        }
        assert_eq!(combined.len(), whole_output.samples.len());
        for (actual, expected) in combined.iter().zip(&whole_output.samples) {
            assert!((actual - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn silent_packet_produces_zero_samples_without_raw_data() {
        let input = format(32, 2, 48_000, IEEE_FLOAT_FORMAT_TAG);
        let normalized = normalize_packet(&input, 0, 64, &[], true).unwrap();
        assert_eq!(normalized.frame_count(), 64);
        assert!(normalized.samples.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn rejects_packet_with_inconsistent_length() {
        let input = format(16, 2, 48_000, PCM_FORMAT_TAG);
        assert_eq!(
            normalize_packet(&input, 0, 2, &[0; 4], false),
            Err(AudioNormalizeError::InvalidPacketLength)
        );
    }
}
