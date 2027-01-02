//! Groups the encoded images in pieces that can be played on their own.

use crate::encoded_segment::{H264Format, H264Sample, SegmentWriter};

pub(super) struct GopAccumulator {
    pub(super) format: H264Format,
    current: Option<SegmentWriter>,
    /// Size of the previous piece, to ask for memory only once for the next.
    previous_len: usize,
}

impl GopAccumulator {
    pub(super) fn new(format: H264Format) -> Self {
        Self {
            format,
            current: None,
            previous_len: 0,
        }
    }

    pub(super) fn push(
        &mut self,
        sample: H264Sample,
    ) -> Result<Option<(u64, u64, Vec<u8>)>, String> {
        let mut completed = None;
        if sample.keyframe {
            if let Some(current) = self.current.as_mut() {
                current.extend_last_to(sample.pts_100ns)?;
            }
            completed = self.finish_if_nonempty();
            // A little more than the last one, which is usually enough.
            let capacity = self.previous_len + self.previous_len / 16;
            self.current = Some(SegmentWriter::new(&self.format, capacity)?);
        }
        // A GOP without an IDR cannot safely become the first item in the
        // rolling buffer. Wait until the encoder emits a clean point.
        if let Some(current) = self.current.as_mut() {
            current.push(&sample)?;
        }
        Ok(completed)
    }

    pub(super) fn finish_if_nonempty(&mut self) -> Option<(u64, u64, Vec<u8>)> {
        let finished = self.current.take()?.finish();
        self.previous_len = finished.2.len();
        Some(finished)
    }
}
