//! Stable, versioned representation of one independently decodable H.264 GOP.
//!
//! The rolling buffer stores these packets, not MP4 files. A single persistent
//! encoder creates all samples, so segment boundaries do not restart the codec.

use std::convert::TryInto;

const MAGIC: &[u8; 8] = b"CLPZH264";
const VERSION: u32 = 1;
/// After the mark and eight numbers.
const SAMPLE_COUNT_OFFSET: usize = 8 + 8 * 4;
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

/// Start and duration in milliseconds of what lasts from one moment to another.
fn segment_time(start_100ns: i64, end_100ns: i64) -> (u64, u64) {
    let start_100ns = start_100ns.max(0);
    let end_100ns = end_100ns.max(start_100ns.saturating_add(1));
    // Convert both endpoints to the buffer's millisecond clock before
    // subtracting. Converting the duration alone can lose an extra
    // millisecond when the GOP starts between millisecond boundaries,
    // leaving a false gap before the next GOP even when the H.264 samples
    // are perfectly contiguous.
    let start_ms = (start_100ns / 10_000) as u64;
    let end_ms = (end_100ns / 10_000) as u64;
    (start_ms, end_ms.saturating_sub(start_ms).max(1))
}

/// The number of images goes in when the segment is finished.
fn write_header(output: &mut Vec<u8>, format: &H264Format) {
    output.extend_from_slice(MAGIC);
    for value in [
        VERSION,
        format.width,
        format.height,
        format.frame_rate,
        format.bitrate,
        format.profile,
        format.level,
        format.sequence_header.len() as u32,
        0,
    ] {
        put_u32(output, value);
    }
    output.extend_from_slice(&format.sequence_header);
}

fn write_sample(output: &mut Vec<u8>, sample: &H264Sample) {
    output.extend_from_slice(&sample.pts_100ns.to_le_bytes());
    output.extend_from_slice(&sample.duration_100ns.to_le_bytes());
    put_u32(output, if sample.keyframe { 1 } else { 0 });
    put_u32(output, sample.data.len() as u32);
    output.extend_from_slice(&sample.data);
}

/// Writes a segment while its images arrive, so they are in memory only once.
pub struct SegmentWriter {
    bytes: Vec<u8>,
    sample_count: u32,
    start_100ns: i64,
    /// Time and place of the newest image.
    last_pts_100ns: i64,
    last_duration_100ns: i64,
    last_offset: usize,
}

impl SegmentWriter {
    /// `capacity` is how much the segment will probably need.
    pub fn new(format: &H264Format, capacity: usize) -> Result<Self, String> {
        if format.sequence_header.is_empty() || format.sequence_header.len() > MAX_SEQUENCE_HEADER {
            return Err("H.264 sequence header is empty or exceeds the size limit".to_owned());
        }
        let mut bytes = Vec::with_capacity(capacity);
        write_header(&mut bytes, format);
        Ok(Self {
            bytes,
            sample_count: 0,
            start_100ns: 0,
            last_pts_100ns: 0,
            last_duration_100ns: 0,
            last_offset: 0,
        })
    }

    pub fn push(&mut self, sample: &H264Sample) -> Result<(), String> {
        if sample.data.is_empty() || sample.data.len() > MAX_SAMPLE_BYTES {
            return Err("An H.264 sample is empty or exceeds the 64 MiB limit".to_owned());
        }
        if self.sample_count == 0 {
            if !sample.keyframe {
                return Err("Every buffered H.264 GOP must begin with a keyframe".to_owned());
            }
            self.start_100ns = sample.pts_100ns;
        } else {
            // When the software encoder cannot keep up, some images are dropped. The
            // previous one is extended to the next, so the player holds a picture
            // instead of finding a hole.
            self.extend_last_to(sample.pts_100ns)?;
        }
        if self.sample_count as usize >= MAX_SAMPLES {
            return Err("H.264 GOP contains too many samples".to_owned());
        }
        self.last_offset = self.bytes.len();
        self.last_pts_100ns = sample.pts_100ns;
        self.last_duration_100ns = sample.duration_100ns.max(1);
        self.sample_count += 1;
        write_sample(&mut self.bytes, sample);
        Ok(())
    }

    /// The newest image stays on the screen until `pts_100ns`.
    pub fn extend_last_to(&mut self, pts_100ns: i64) -> Result<(), String> {
        let duration = pts_100ns
            .checked_sub(self.last_pts_100ns)
            .filter(|duration| *duration > 0)
            .ok_or_else(|| {
                format!(
                    "H.264 encoder returned non-increasing presentation timestamps: previous PTS {}, current PTS {pts_100ns}",
                    self.last_pts_100ns
                )
            })?;
        self.last_duration_100ns = duration;
        let duration_offset = self.last_offset + size_of::<i64>();
        self.bytes[duration_offset..duration_offset + size_of::<i64>()]
            .copy_from_slice(&duration.to_le_bytes());
        Ok(())
    }

    /// Returns the start, the duration and the segment.
    pub fn finish(mut self) -> (u64, u64, Vec<u8>) {
        self.bytes[SAMPLE_COUNT_OFFSET..SAMPLE_COUNT_OFFSET + size_of::<u32>()]
            .copy_from_slice(&self.sample_count.to_le_bytes());
        let (start_ms, duration_ms) = segment_time(
            self.start_100ns,
            self.last_pts_100ns.saturating_add(self.last_duration_100ns),
        );
        (start_ms, duration_ms, self.bytes)
    }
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

    fn write(segment: &H264Segment) -> Result<(u64, u64, Vec<u8>), String> {
        let mut writer = SegmentWriter::new(&segment.format, 0)?;
        for sample in &segment.samples {
            writer.push(sample)?;
        }
        Ok(writer.finish())
    }

    #[test]
    fn round_trips_a_gop() {
        let original = sample_segment();
        let (start_ms, duration_ms, encoded) = write(&original).unwrap();
        assert_eq!((start_ms, duration_ms), (0, 33));
        assert_eq!(decode_segment(&encoded).unwrap(), original);
        assert_eq!(segment_format(&encoded).unwrap(), original.format);
    }

    #[test]
    fn rejects_a_gop_that_does_not_start_with_a_keyframe() {
        let mut segment = sample_segment();
        segment.samples[0].keyframe = false;
        assert!(write(&segment).is_err());
    }

    #[test]
    fn segments_leave_no_millisecond_gaps() {
        let mut segment = sample_segment();
        segment.samples[0].pts_100ns = 9_999;
        segment.samples[1].pts_100ns = 20_001;
        segment.samples[1].duration_100ns = 16_667;

        // floor(36,668 / 10,000) - floor(9,999 / 10,000) = 3 ms.
        // Flooring (end - start) instead would incorrectly report 2 ms.
        let (start_ms, duration_ms, _) = write(&segment).unwrap();
        assert_eq!((start_ms, duration_ms), (0, 3));
    }
}
