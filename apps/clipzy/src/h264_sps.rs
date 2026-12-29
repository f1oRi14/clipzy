//! Minimal H.264 sequence-parameter-set (SPS) reader.
//!
//! clipzy stores encoded pictures in the order the encoder emits them, so it
//! may only use an encoder whose stream never reorders pictures. Some hardware
//! encoders do not answer that question through their settings API, but the SPS
//! they write states it for every decoder. This module reads only that answer.

/// Whether the SPS in `header` guarantees that decoding order equals display
/// order. Anything missing, truncated, or unusual returns `false`.
pub fn sps_forbids_picture_reordering(header: &[u8]) -> bool {
    find_sps(header)
        .map(remove_emulation_prevention)
        .and_then(|sps| max_reordered_pictures(&sps))
        == Some(0)
}

/// Returns the first SPS NAL unit, including its one-byte NAL header.
fn find_sps(header: &[u8]) -> Option<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= header.len() {
        if header[index..index + 3] == [0, 0, 1] {
            starts.push(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    for (position, &start) in starts.iter().enumerate() {
        let end = starts
            .get(position + 1)
            .map_or(header.len(), |next| next - 3);
        if header.get(start).is_some_and(|byte| byte & 0x1f == 7) {
            return Some(&header[start..end]);
        }
    }
    None
}

fn remove_emulation_prevention(nal: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        output.push(byte);
    }
    output
}

/// Upper bound of pictures that can precede another in decoding order while
/// following it in display order. `None` means the SPS does not state a bound.
fn max_reordered_pictures(sps: &[u8]) -> Option<u32> {
    let mut bits = BitReader::new(sps);
    // Picture order count type 2 defines output order as decoding order.
    if skip_through_order_count(&mut bits)? == 2 {
        return Some(0);
    }
    if !skip_to_video_usability(&mut bits)? {
        return None;
    }
    skip_to_color(&mut bits)?;
    if bits.flag()? {
        bits.skip(4)?;
        if bits.flag()? {
            bits.skip(24)?;
        }
    }
    if bits.flag()? {
        bits.ue()?;
        bits.ue()?;
    }
    if bits.flag()? {
        bits.skip(65)?;
    }
    let nal_hrd = bits.flag()?;
    if nal_hrd {
        bits.skip_hrd()?;
    }
    let vcl_hrd = bits.flag()?;
    if vcl_hrd {
        bits.skip_hrd()?;
    }
    if nal_hrd || vcl_hrd {
        bits.skip(1)?;
    }
    bits.skip(1)?;
    if !bits.flag()? {
        return None;
    }
    bits.skip(1)?;
    for _ in 0..4 {
        bits.ue()?;
    }
    bits.ue()
}

/// Full-range flag plus the H.273 codes for primaries, transfer, and matrix.
#[cfg(test)]
pub fn sps_color_description(header: &[u8]) -> Option<(bool, [u32; 3])> {
    let sps = remove_emulation_prevention(find_sps(header)?);
    let mut bits = BitReader::new(&sps);
    skip_through_order_count(&mut bits)?;
    if !skip_to_video_usability(&mut bits)? {
        return None;
    }
    skip_to_color(&mut bits)?;
    if !bits.flag()? {
        return None;
    }
    bits.skip(3)?;
    let full_range = bits.flag()?;
    if !bits.flag()? {
        return None;
    }
    Some((full_range, [bits.bits(8)?, bits.bits(8)?, bits.bits(8)?]))
}

/// Reads from the NAL header up to the picture order count fields and returns
/// the picture order count type.
fn skip_through_order_count(bits: &mut BitReader<'_>) -> Option<u32> {
    bits.skip(8)?; // NAL header
    let profile = bits.bits(8)?;
    bits.skip(16)?; // constraint flags and level
    bits.ue()?; // seq_parameter_set_id
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format = bits.ue()?;
        if chroma_format == 3 {
            bits.skip(1)?;
        }
        bits.ue()?; // luma bit depth
        bits.ue()?; // chroma bit depth
        bits.skip(1)?; // lossless bypass
        if bits.flag()? {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if bits.flag()? {
                    bits.skip_scaling_list(if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.ue()?; // log2_max_frame_num
    let order_count_type = bits.ue()?;
    match order_count_type {
        0 => {
            bits.ue()?;
        }
        1 => {
            bits.skip(1)?;
            bits.ue()?;
            bits.ue()?;
            let cycle = bits.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                bits.ue()?;
            }
        }
        2 => {}
        _ => return None,
    }
    Some(order_count_type)
}

/// Reads the picture geometry and returns whether usability information follows.
fn skip_to_video_usability(bits: &mut BitReader<'_>) -> Option<bool> {
    bits.ue()?; // max_num_ref_frames
    bits.skip(1)?;
    bits.ue()?; // width
    bits.ue()?; // height
    if !bits.flag()? {
        bits.skip(1)?;
    }
    bits.skip(1)?;
    if bits.flag()? {
        for _ in 0..4 {
            bits.ue()?; // cropping
        }
    }
    bits.flag()
}

/// Skips the usability fields that precede the video signal description.
fn skip_to_color(bits: &mut BitReader<'_>) -> Option<()> {
    if bits.flag()? && bits.bits(8)? == 255 {
        bits.skip(32)?;
    }
    if bits.flag()? {
        bits.skip(1)?;
    }
    Some(())
}

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.position / 8)?;
            value = (value << 1) | u32::from(byte >> (7 - self.position % 8) & 1);
            self.position += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        self.bits(1).map(|bit| bit == 1)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.position += count;
        (self.position <= self.data.len() * 8).then_some(())
    }

    /// Unsigned Exp-Golomb value. Signed fields use the same code length.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1_u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        let magnitude = i32::try_from(code.div_ceil(2)).ok()?;
        Some(if code % 2 == 1 { magnitude } else { -magnitude })
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let (mut last, mut next) = (8_i32, 8_i32);
        for _ in 0..size {
            if next != 0 {
                next = (last + self.se()?).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Some(())
    }

    fn skip_hrd(&mut self) -> Option<()> {
        let count = self.ue()?;
        if count > 31 {
            return None;
        }
        self.skip(8)?;
        for _ in 0..=count {
            self.ue()?;
            self.ue()?;
            self.skip(1)?;
        }
        self.skip(20)
    }
}

#[cfg(test)]
mod tests {
    use super::sps_forbids_picture_reordering;

    #[derive(Default)]
    struct BitWriter {
        bits: Vec<bool>,
    }

    impl BitWriter {
        fn put(&mut self, value: u32, count: u32) -> &mut Self {
            for shift in (0..count).rev() {
                self.bits.push(value >> shift & 1 == 1);
            }
            self
        }

        fn ue(&mut self, value: u32) -> &mut Self {
            let length = (value + 1).ilog2();
            self.put(0, length).put(value + 1, length + 1)
        }

        /// Annex B stream: SPS with stop bit and emulation prevention, then PPS.
        fn finish(&mut self) -> Vec<u8> {
            self.put(1, 1);
            while !self.bits.len().is_multiple_of(8) {
                self.bits.push(false);
            }
            let mut stream = vec![0, 0, 0, 1];
            let mut zeros = 0;
            for byte in self.bits.chunks(8) {
                let byte = byte.iter().fold(0_u8, |all, bit| all << 1 | u8::from(*bit));
                if zeros >= 2 && byte <= 3 {
                    stream.push(3);
                    zeros = 0;
                }
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                stream.push(byte);
            }
            stream.extend([0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
            stream
        }
    }

    fn high_profile_sps(order_count_type: u32, reorder: Option<u32>) -> Vec<u8> {
        let mut sps = BitWriter::default();
        sps.put(0x67, 8).put(100, 8).put(0, 8).put(42, 8).ue(0);
        sps.ue(1).ue(0).ue(0).put(0, 1).put(0, 1); // chroma, depths, no matrices
        sps.ue(4).ue(order_count_type);
        if order_count_type == 0 {
            sps.ue(4);
        }
        sps.ue(1).put(0, 1).ue(119).ue(67).put(1, 1).put(1, 1);
        sps.put(1, 1).ue(0).ue(0).ue(0).ue(4); // 1088 cropped to 1080
        let Some(reorder) = reorder else {
            return sps.put(0, 1).finish();
        };
        sps.put(1, 1); // VUI present
        sps.put(0, 1).put(0, 1).put(0, 1).put(0, 1);
        sps.put(1, 1).put(1, 32).put(120, 32).put(1, 1); // timing with zero runs
        sps.put(1, 1).ue(0).put(0, 8).ue(1_000).ue(1_000).put(0, 1);
        sps.put(0, 20).put(0, 1).put(0, 1); // HRD tail, no VCL HRD, low delay
        sps.put(0, 1).put(1, 1).put(1, 1);
        sps.ue(0).ue(0).ue(16).ue(16).ue(reorder).ue(1);
        sps.finish()
    }

    #[test]
    fn order_count_type_two_guarantees_display_order() {
        assert!(sps_forbids_picture_reordering(&high_profile_sps(2, None)));
    }

    #[test]
    fn declared_reorder_limit_decides_for_other_order_count_types() {
        assert!(sps_forbids_picture_reordering(&high_profile_sps(
            0,
            Some(0)
        )));
        assert!(!sps_forbids_picture_reordering(&high_profile_sps(
            0,
            Some(2)
        )));
    }

    #[test]
    fn missing_or_truncated_information_is_not_a_guarantee() {
        assert!(!sps_forbids_picture_reordering(&high_profile_sps(0, None)));
        assert!(!sps_forbids_picture_reordering(&[]));
        assert!(!sps_forbids_picture_reordering(&[0, 0, 0, 1, 0x68, 0xee]));
        let complete = high_profile_sps(0, Some(0));
        let sps_length = complete.len() - 8;
        for length in 0..sps_length - 2 {
            assert!(!sps_forbids_picture_reordering(&complete[..length]));
        }
    }
}
