//! Stable, versioned representation of one independently decodable H.264 GOP.
//!
//! The rolling buffer stores these packets, not MP4 files. A single persistent
//! encoder creates all samples, so segment boundaries do not restart the codec.

use std::convert::TryInto;

const MAGIC: &[u8; 8] = b"CLPZH264";
const VERSION: u32 = 1;
const MAX_SEQUENCE_HEADER: usize = 1024 * 1024;
const MAX_SAMPLE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SAMPLES: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264Format {
    pub width: u32,
    pub height: u32,
    pub frame_rate: u32,
    pub bitrate: u32,
    pub profile: u32,
    pub level: u32,
    pub sequence_header: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264Sample {
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264Segment {
    pub format: H264Format,
    pub samples: Vec<H264Sample>,
}

impl H264Segment {
    pub fn start_ms(&self) -> Result<u64, String> {
        let first = self
            .samples
            .first()
            .ok_or_else(|| "H.264 GOP is empty".to_owned())?;
        Ok((first.pts_100ns.max(0) / 10_000) as u64)
    }

    pub fn duration_ms(&self) -> Result<u64, String> {
        let first = self
            .samples
            .first()
            .ok_or_else(|| "H.264 GOP is empty".to_owned())?;
        let last = self.samples.last().expect("nonempty samples");
        let start_100ns = first.pts_100ns.max(0);
        let end_100ns = last
            .pts_100ns
            .saturating_add(last.duration_100ns.max(1))
            .max(start_100ns.saturating_add(1));

        // Convert both endpoints to the buffer's millisecond clock before
        // subtracting. Converting the duration alone can lose an extra
        // millisecond when the GOP starts between millisecond boundaries,
        // leaving a false gap before the next GOP even when the H.264 samples
        // are perfectly contiguous.
        let start_ms = (start_100ns / 10_000) as u64;
        let end_ms = (end_100ns / 10_000) as u64;
        Ok(end_ms.saturating_sub(start_ms).max(1))
    }
}

pub fn encode_segment(segment: &H264Segment) -> Result<Vec<u8>, String> {
    if segment.samples.is_empty() {
        return Err("Cannot serialize an empty H.264 GOP".to_owned());
    }
    if !segment.samples[0].keyframe {
        return Err("Every buffered H.264 GOP must begin with a keyframe".to_owned());
    }
    if segment.format.sequence_header.is_empty()
        || segment.format.sequence_header.len() > MAX_SEQUENCE_HEADER
    {
        return Err("H.264 sequence header is empty or exceeds the size limit".to_owned());
    }
    if segment.samples.len() > MAX_SAMPLES {
        return Err("H.264 GOP contains too many samples".to_owned());
    }

    let mut output = Vec::new();
    output.extend_from_slice(MAGIC);
    put_u32(&mut output, VERSION);
    put_u32(&mut output, segment.format.width);
    put_u32(&mut output, segment.format.height);
    put_u32(&mut output, segment.format.frame_rate);
    put_u32(&mut output, segment.format.bitrate);
    put_u32(&mut output, segment.format.profile);
    put_u32(&mut output, segment.format.level);
    put_u32(&mut output, segment.format.sequence_header.len() as u32);
    put_u32(&mut output, segment.samples.len() as u32);
    output.extend_from_slice(&segment.format.sequence_header);

    let mut previous_pts = None;
    for sample in &segment.samples {
        if sample.data.is_empty() || sample.data.len() > MAX_SAMPLE_BYTES {
            return Err("An H.264 sample is empty or exceeds the 64 MiB limit".to_owned());
        }
        if sample.duration_100ns <= 0 {
            return Err("An H.264 sample has an invalid duration".to_owned());
        }
        if previous_pts.is_some_and(|previous| sample.pts_100ns < previous) {
            return Err("H.264 sample timestamps are not monotonic".to_owned());
        }
        previous_pts = Some(sample.pts_100ns);
        output.extend_from_slice(&sample.pts_100ns.to_le_bytes());
        output.extend_from_slice(&sample.duration_100ns.to_le_bytes());
        put_u32(&mut output, if sample.keyframe { 1 } else { 0 });
        put_u32(&mut output, sample.data.len() as u32);
        output.extend_from_slice(&sample.data);
    }
    Ok(output)
}

/// Reads only the format, without the images.
pub fn segment_format(bytes: &[u8]) -> Result<H264Format, String> {
    read_header(&mut Cursor::new(bytes)).map(|(format, _)| format)
}

/// Returns the format and the number of samples that follow.
fn read_header(cursor: &mut Cursor<'_>) -> Result<(H264Format, usize), String> {
    if cursor.take(8)? != MAGIC {
        return Err("Rolling-buffer payload is not a clipzy H.264 GOP".to_owned());
    }
    let version = cursor.u32()?;
    if version != VERSION {
        return Err(format!("Unsupported clipzy H.264 GOP version: {version}"));
    }
    let width = cursor.u32()?;
    let height = cursor.u32()?;
    let frame_rate = cursor.u32()?;
    let bitrate = cursor.u32()?;
    let profile = cursor.u32()?;
    let level = cursor.u32()?;
    let sequence_header_len = cursor.u32()? as usize;
    let sample_count = cursor.u32()? as usize;

    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 || frame_rate == 0 {
        return Err("H.264 GOP contains invalid video dimensions or frame rate".to_owned());
    }
    if sequence_header_len == 0 || sequence_header_len > MAX_SEQUENCE_HEADER {
        return Err("H.264 GOP contains an invalid sequence-header length".to_owned());
    }
    if sample_count == 0 || sample_count > MAX_SAMPLES {
        return Err("H.264 GOP contains an invalid sample count".to_owned());
    }

    let format = H264Format {
        width,
        height,
        frame_rate,
        bitrate,
        profile,
        level,
        sequence_header: cursor.take(sequence_header_len)?.to_vec(),
    };
    Ok((format, sample_count))
}

pub fn decode_segment(bytes: &[u8]) -> Result<H264Segment, String> {
    let mut cursor = Cursor::new(bytes);
    let (format, sample_count) = read_header(&mut cursor)?;
    let mut samples = Vec::with_capacity(sample_count);
    let mut previous_pts = None;
    for _ in 0..sample_count {
        let pts_100ns = cursor.i64()?;
        let duration_100ns = cursor.i64()?;
        let flags = cursor.u32()?;
        let sample_len = cursor.u32()? as usize;
        if sample_len == 0 || sample_len > MAX_SAMPLE_BYTES {
            return Err("H.264 GOP contains an invalid encoded-sample length".to_owned());
        }
        if duration_100ns <= 0 || previous_pts.is_some_and(|p| pts_100ns < p) {
            return Err("H.264 GOP contains invalid sample timestamps".to_owned());
        }
        previous_pts = Some(pts_100ns);
        samples.push(H264Sample {
            pts_100ns,
            duration_100ns,
            keyframe: flags & 1 != 0,
            data: cursor.take(sample_len)?.to_vec(),
        });
    }
    if cursor.remaining() != 0 {
        return Err("H.264 GOP contains unexpected trailing bytes".to_owned());
    }
    if !samples[0].keyframe {
        return Err("H.264 GOP does not begin with a keyframe".to_owned());
    }

    Ok(H264Segment { format, samples })
}

fn put_u32(target: &mut Vec<u8>, value: u32) {
    target.extend_from_slice(&value.to_le_bytes());
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], String> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| "H.264 GOP size overflow".to_owned())?;
        let value = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| "H.264 GOP is truncated".to_owned())?;
        self.offset = end;
        Ok(value)
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }

    fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_le_bytes(
            self.take(8)?.try_into().expect("eight bytes"),
        ))
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_segment() -> H264Segment {
        H264Segment {
            format: H264Format {
                width: 1920,
                height: 1080,
                frame_rate: 60,
                bitrate: 12_000_000,
                profile: 100,
                level: 40,
                sequence_header: vec![0, 0, 0, 1, 0x67, 0x64, 0, 0x28],
            },
            samples: vec![
                H264Sample {
                    pts_100ns: 0,
                    duration_100ns: 166_667,
                    keyframe: true,
                    data: vec![1, 2, 3],
                },
                H264Sample {
                    pts_100ns: 166_667,
                    duration_100ns: 166_667,
                    keyframe: false,
                    data: vec![4, 5],
                },
            ],
        }
    }

    #[test]
    fn round_trips_a_gop() {
        let original = sample_segment();
        let encoded = encode_segment(&original).unwrap();
        assert_eq!(decode_segment(&encoded).unwrap(), original);
        assert_eq!(segment_format(&encoded).unwrap(), original.format);
    }

    #[test]
    fn rejects_a_gop_that_does_not_start_with_a_keyframe() {
        let mut segment = sample_segment();
        segment.samples[0].keyframe = false;
        assert!(encode_segment(&segment).is_err());
    }

    #[test]
    fn segment_duration_uses_aligned_endpoints_to_avoid_millisecond_gaps() {
        let mut segment = sample_segment();
        segment.samples[0].pts_100ns = 9_999;
        segment.samples[0].duration_100ns = 10_002;
        segment.samples[1].pts_100ns = 20_001;
        segment.samples[1].duration_100ns = 16_667;

        // floor(36,668 / 10,000) - floor(9,999 / 10,000) = 3 ms.
        // Flooring (end - start) instead would incorrectly report 2 ms.
        assert_eq!(segment.duration_ms().unwrap(), 3);
    }
}
