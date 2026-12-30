//! Groups the encoded images in pieces that can be played on their own.

use crate::encoded_segment::{H264Format, H264Sample, H264Segment, encode_segment};

pub(super) struct GopAccumulator {
    pub(super) format: H264Format,
    pub(super) samples: Vec<H264Sample>,
}

impl GopAccumulator {
    pub(super) fn new(format: H264Format) -> Self {
        Self {
            format,
            samples: Vec::new(),
        }
    }

    pub(super) fn push(
        &mut self,
        sample: H264Sample,
    ) -> Result<Option<(u64, u64, Vec<u8>)>, String> {
        let mut completed = None;

        // When the software encoder cannot keep up, some images are dropped. The
        // previous one is extended to the next, so the player holds a picture
        // instead of finding a hole.
        if let Some(previous) = self.samples.last_mut() {
            let duration = sample
                .pts_100ns
                .checked_sub(previous.pts_100ns)
                .filter(|duration| *duration > 0)
                .ok_or_else(|| {
                    format!(
                        "H.264 encoder returned non-increasing presentation timestamps: previous PTS {}, current PTS {}",
                        previous.pts_100ns, sample.pts_100ns
                    )
                })?;
            previous.duration_100ns = duration;
        }

        if sample.keyframe && !self.samples.is_empty() {
            completed = Some(self.finish_current()?);
        }
        if self.samples.is_empty() && !sample.keyframe {
            // A GOP without an IDR cannot safely become the first item in the
            // rolling buffer. Wait until the encoder emits a clean point.
            return Ok(completed);
        }
        self.samples.push(sample);
        Ok(completed)
    }

    pub(super) fn finish_current(&mut self) -> Result<(u64, u64, Vec<u8>), String> {
        let segment = H264Segment {
            format: self.format.clone(),
            samples: std::mem::take(&mut self.samples),
        };
        let start_ms = segment.start_ms()?;
        let duration_ms = segment.duration_ms()?;
        let payload = encode_segment(&segment)?;
        Ok((start_ms, duration_ms, payload))
    }

    pub(super) fn finish_if_nonempty(&mut self) -> Result<Option<(u64, u64, Vec<u8>)>, String> {
        if self.samples.is_empty() {
            Ok(None)
        } else {
            self.finish_current().map(Some)
        }
    }
}
