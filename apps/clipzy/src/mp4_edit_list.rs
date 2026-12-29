//! Minimal ISO BMFF presentation trimming for clipzy's MP4 video track. Audio
//! tracks already begin at the requested replay boundary and remain untouched.
//!
//! The compressed H.264 stream is left untouched. An edit list
//! tells players to decode the preceding GOP as preroll, but only present the
//! requested interval. This avoids cutting reference frames or re-encoding.

use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAX_MOOV_BYTES: u64 = 128 * 1024 * 1024;
const HNS_PER_SECOND: u128 = 10_000_000;

#[derive(Debug, Clone, Copy)]
struct BoxInfo {
    kind: [u8; 4],
    start: usize,
    size: usize,
    header_len: usize,
}

#[derive(Debug, Clone, Copy)]
struct TimeHeader {
    timescale: u32,
    duration: u64,
    duration_offset: usize,
    duration_width: usize,
}

struct TrimmedMoov {
    bytes: Vec<u8>,
    duration_ms: u64,
}

fn read_u32(bytes: &[u8], offset: usize, context: &str) -> Result<u32, String> {
    let field = bytes
        .get(offset..offset.saturating_add(4))
        .ok_or_else(|| format!("MP4 {context} field is truncated"))?;
    Ok(u32::from_be_bytes(
        field.try_into().expect("four-byte slice"),
    ))
}

fn read_u64(bytes: &[u8], offset: usize, context: &str) -> Result<u64, String> {
    let field = bytes
        .get(offset..offset.saturating_add(8))
        .ok_or_else(|| format!("MP4 {context} field is truncated"))?;
    Ok(u64::from_be_bytes(
        field.try_into().expect("eight-byte slice"),
    ))
}

fn parse_boxes(bytes: &[u8], start: usize, end: usize) -> Result<Vec<BoxInfo>, String> {
    if start > end || end > bytes.len() {
        return Err("MP4 box range is outside its parent".to_owned());
    }

    let mut boxes = Vec::new();
    let mut offset = start;
    while offset < end {
        if end.saturating_sub(offset) < 8 {
            return Err("MP4 contains a truncated box header".to_owned());
        }
        let size32 = read_u32(bytes, offset, "box size")?;
        let kind: [u8; 4] = bytes[offset + 4..offset + 8]
            .try_into()
            .expect("four-byte box type");
        let (size, header_len) = match size32 {
            0 => (end - offset, 8usize),
            1 => {
                if end.saturating_sub(offset) < 16 {
                    return Err("MP4 contains a truncated extended box header".to_owned());
                }
                let extended = read_u64(bytes, offset + 8, "extended box size")?;
                let size = usize::try_from(extended)
                    .map_err(|_| "MP4 box is too large for this process".to_owned())?;
                (size, 16usize)
            }
            value => (value as usize, 8usize),
        };
        if size < header_len || size > end - offset {
            return Err(format!(
                "MP4 box {:?} has an invalid size",
                String::from_utf8_lossy(&kind)
            ));
        }
        boxes.push(BoxInfo {
            kind,
            start: offset,
            size,
            header_len,
        });
        offset = offset
            .checked_add(size)
            .ok_or_else(|| "MP4 box offset overflow".to_owned())?;
    }
    if offset != end {
        return Err("MP4 boxes do not fill their parent exactly".to_owned());
    }
    Ok(boxes)
}

fn exactly_one_box(boxes: &[BoxInfo], kind: [u8; 4], context: &str) -> Result<BoxInfo, String> {
    let mut found = boxes.iter().filter(|item| item.kind == kind);
    let first = found
        .next()
        .copied()
        .ok_or_else(|| format!("MP4 is missing {context}"))?;
    if found.next().is_some() {
        return Err(format!("MP4 contains multiple {context} boxes"));
    }
    Ok(first)
}

fn ensure_field_in_box(
    item: BoxInfo,
    absolute_offset: usize,
    field_width: usize,
    context: &str,
) -> Result<(), String> {
    let box_end = item
        .start
        .checked_add(item.size)
        .ok_or_else(|| format!("MP4 {context} box bounds overflow"))?;
    let field_end = absolute_offset
        .checked_add(field_width)
        .ok_or_else(|| format!("MP4 {context} field bounds overflow"))?;
    let payload_start = item
        .start
        .checked_add(item.header_len)
        .ok_or_else(|| format!("MP4 {context} payload bounds overflow"))?;
    if absolute_offset < payload_start || field_end > box_end {
        return Err(format!("MP4 {context} field exceeds its box bounds"));
    }
    Ok(())
}

fn parse_time_header(bytes: &[u8], item: BoxInfo, context: &str) -> Result<TimeHeader, String> {
    let payload = item.start + item.header_len;
    ensure_field_in_box(item, payload, 4, context)?;
    let version = *bytes
        .get(payload)
        .ok_or_else(|| format!("MP4 {context} is truncated"))?;
    let (timescale_offset, duration_offset, duration_width) = match version {
        0 => (12usize, 16usize, 4usize),
        1 => (20usize, 24usize, 8usize),
        _ => return Err(format!("MP4 {context} uses unsupported version {version}")),
    };
    let timescale_absolute = payload
        .checked_add(timescale_offset)
        .ok_or_else(|| format!("MP4 {context} timescale offset overflow"))?;
    ensure_field_in_box(item, timescale_absolute, 4, context)?;
    let timescale = read_u32(bytes, timescale_absolute, context)?;
    if timescale == 0 {
        return Err(format!("MP4 {context} has a zero timescale"));
    }
    let duration_absolute = payload
        .checked_add(duration_offset)
        .ok_or_else(|| format!("MP4 {context} duration offset overflow"))?;
    ensure_field_in_box(item, duration_absolute, duration_width, context)?;
    let duration = if duration_width == 4 {
        u64::from(read_u32(bytes, duration_absolute, context)?)
    } else {
        read_u64(bytes, duration_absolute, context)?
    };
    let unknown_duration = if duration_width == 4 {
        duration == u64::from(u32::MAX)
    } else {
        duration == u64::MAX
    };
    if duration == 0 || unknown_duration {
        return Err(format!("MP4 {context} has an unknown or invalid duration"));
    }
    Ok(TimeHeader {
        timescale,
        duration,
        duration_offset: duration_absolute,
        duration_width,
    })
}

fn parse_track_header_duration(bytes: &[u8], item: BoxInfo) -> Result<(usize, usize), String> {
    let payload = item.start + item.header_len;
    ensure_field_in_box(item, payload, 4, "track header")?;
    let version = *bytes
        .get(payload)
        .ok_or_else(|| "MP4 track header is truncated".to_owned())?;
    let (offset, width) = match version {
        0 => (20usize, 4usize),
        1 => (28usize, 8usize),
        _ => {
            return Err(format!(
                "MP4 track header uses unsupported version {version}"
            ));
        }
    };
    let absolute = payload
        .checked_add(offset)
        .ok_or_else(|| "MP4 track duration offset overflow".to_owned())?;
    ensure_field_in_box(item, absolute, width, "track duration")?;
    let duration = if width == 4 {
        u64::from(read_u32(bytes, absolute, "track duration")?)
    } else {
        read_u64(bytes, absolute, "track duration")?
    };
    let unknown_duration = if width == 4 {
        duration == u64::from(u32::MAX)
    } else {
        duration == u64::MAX
    };
    if duration == 0 || unknown_duration {
        return Err("MP4 track duration is unknown or invalid".to_owned());
    }
    Ok((absolute, width))
}

fn write_box_size(bytes: &mut [u8], item: BoxInfo, new_size: usize) -> Result<(), String> {
    if new_size < item.header_len {
        return Err("MP4 box cannot be smaller than its header".to_owned());
    }
    if item.header_len == 8 {
        let size = u32::try_from(new_size)
            .map_err(|_| "MP4 box exceeds the 32-bit size limit".to_owned())?;
        bytes[item.start..item.start + 4].copy_from_slice(&size.to_be_bytes());
    } else {
        let size = u64::try_from(new_size).map_err(|_| "MP4 box size overflow".to_owned())?;
        bytes[item.start + 8..item.start + 16].copy_from_slice(&size.to_be_bytes());
    }
    Ok(())
}

fn write_duration(bytes: &mut [u8], offset: usize, width: usize, value: u64) -> Result<(), String> {
    if width == 4 {
        let value = u32::try_from(value)
            .map_err(|_| "Trimmed MP4 duration exceeds its version-0 field".to_owned())?;
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    } else {
        bytes[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
    }
    Ok(())
}

fn scale_floor(value: u64, numerator: u32, denominator: u32) -> Result<u64, String> {
    if denominator == 0 {
        return Err("MP4 timescale cannot be zero".to_owned());
    }
    let scaled = u128::from(value) * u128::from(numerator) / u128::from(denominator);
    u64::try_from(scaled).map_err(|_| "MP4 time conversion overflow".to_owned())
}

fn scale_ceil_hns(value: u64, timescale: u32) -> Result<u64, String> {
    let product = u128::from(value) * u128::from(timescale);
    let ticks = product
        .checked_add(HNS_PER_SECOND - 1)
        .ok_or_else(|| "MP4 media-time conversion overflow".to_owned())?
        / HNS_PER_SECOND;
    u64::try_from(ticks).map_err(|_| "MP4 media-time conversion overflow".to_owned())
}

fn trim_moov(
    moov: &[u8],
    media_start_100ns: u64,
    requested_duration_100ns: u64,
) -> Result<TrimmedMoov, String> {
    let outer = parse_boxes(moov, 0, moov.len())?;
    if outer.len() != 1 || outer[0].kind != *b"moov" || outer[0].size != moov.len() {
        return Err("MP4 movie metadata box is malformed".to_owned());
    }
    if requested_duration_100ns == 0 {
        return Err("Requested MP4 presentation duration is zero".to_owned());
    }

    let moov_box = outer[0];
    let children = parse_boxes(moov, moov_box.header_len, moov.len())?;
    let mvhd_box = exactly_one_box(&children, *b"mvhd", "movie header")?;
    let mut video_tracks = Vec::new();
    for candidate in children.iter().filter(|item| item.kind == *b"trak") {
        let candidate_children = parse_boxes(
            moov,
            candidate.start + candidate.header_len,
            candidate.start + candidate.size,
        )?;
        let Some(mdia_box) = candidate_children.iter().find(|item| item.kind == *b"mdia") else {
            continue;
        };
        let media_children = parse_boxes(
            moov,
            mdia_box.start + mdia_box.header_len,
            mdia_box.start + mdia_box.size,
        )?;
        let Some(hdlr_box) = media_children.iter().find(|item| item.kind == *b"hdlr") else {
            continue;
        };
        let handler_type_offset = hdlr_box.start + hdlr_box.header_len + 8;
        ensure_field_in_box(*hdlr_box, handler_type_offset, 4, "handler type")?;
        if moov.get(handler_type_offset..handler_type_offset + 4) == Some(&b"vide"[..]) {
            video_tracks.push(*candidate);
        }
    }
    if video_tracks.len() != 1 {
        return Err(format!(
            "MP4 must contain exactly one video track; found {}",
            video_tracks.len()
        ));
    }
    let trak_box = video_tracks[0];
    let mvhd = parse_time_header(moov, mvhd_box, "movie header")?;
    let track_children = parse_boxes(
        moov,
        trak_box.start + trak_box.header_len,
        trak_box.start + trak_box.size,
    )?;
    if track_children.iter().any(|item| item.kind == *b"edts") {
        return Err(
            "MP4 already contains an edit list; refusing to apply a second trim".to_owned(),
        );
    }
    let tkhd_box = exactly_one_box(&track_children, *b"tkhd", "track header")?;
    let mdia_box = exactly_one_box(&track_children, *b"mdia", "media information")?;
    let (tkhd_duration_offset, tkhd_duration_width) = parse_track_header_duration(moov, tkhd_box)?;
    let media_children = parse_boxes(
        moov,
        mdia_box.start + mdia_box.header_len,
        mdia_box.start + mdia_box.size,
    )?;
    let mdhd_box = exactly_one_box(&media_children, *b"mdhd", "media header")?;
    let hdlr_box = exactly_one_box(&media_children, *b"hdlr", "handler")?;
    let handler_type_offset = hdlr_box
        .start
        .checked_add(hdlr_box.header_len)
        .and_then(|offset| offset.checked_add(8))
        .ok_or_else(|| "MP4 handler type offset overflow".to_owned())?;
    ensure_field_in_box(hdlr_box, handler_type_offset, 4, "handler type")?;
    let handler_type = moov
        .get(handler_type_offset..handler_type_offset + 4)
        .ok_or_else(|| "MP4 handler box is truncated".to_owned())?;
    if handler_type != &b"vide"[..] {
        return Err("MP4 track is not a video track".to_owned());
    }
    let mdhd = parse_time_header(moov, mdhd_box, "media header")?;

    let media_start_ticks = scale_ceil_hns(media_start_100ns, mdhd.timescale)?;
    if media_start_ticks >= mdhd.duration {
        return Err("Requested MP4 trim starts after the available video".to_owned());
    }
    let requested_media_ticks = scale_floor(requested_duration_100ns, mdhd.timescale, 10_000_000)?;
    let available_media_ticks = mdhd.duration - media_start_ticks;
    let visible_media_ticks = requested_media_ticks.min(available_media_ticks);
    if visible_media_ticks == 0 {
        return Err("Requested MP4 trim contains no presentable video".to_owned());
    }
    let movie_duration = scale_floor(visible_media_ticks, mvhd.timescale, mdhd.timescale)?;
    if movie_duration == 0 {
        return Err("Requested MP4 presentation duration is below the movie timescale".to_owned());
    }
    let media_time = i64::try_from(media_start_ticks)
        .map_err(|_| "MP4 edit-list media time exceeds its signed field".to_owned())?;

    // ISO BMFF elst version 1: full-box header, one entry, 64-bit segment
    // duration, signed 64-bit media time, and media rate 1.0.
    let mut edit_list = Vec::with_capacity(28);
    edit_list.extend_from_slice(&0x0100_0000u32.to_be_bytes());
    edit_list.extend_from_slice(&1u32.to_be_bytes());
    edit_list.extend_from_slice(&movie_duration.to_be_bytes());
    edit_list.extend_from_slice(&media_time.to_be_bytes());
    edit_list.extend_from_slice(&1i16.to_be_bytes());
    edit_list.extend_from_slice(&0i16.to_be_bytes());

    let edit_list_box_size = 8usize + edit_list.len();
    let mut edts = Vec::with_capacity(8 + edit_list_box_size);
    edts.extend_from_slice(
        &(u32::try_from(edit_list_box_size + 8)
            .map_err(|_| "MP4 edit-list box is too large".to_owned())?)
        .to_be_bytes(),
    );
    edts.extend_from_slice(b"edts");
    edts.extend_from_slice(
        &(u32::try_from(edit_list_box_size)
            .map_err(|_| "MP4 edit-list box is too large".to_owned())?)
        .to_be_bytes(),
    );
    edts.extend_from_slice(b"elst");
    edts.extend_from_slice(&edit_list);

    let insert_at = tkhd_box
        .start
        .checked_add(tkhd_box.size)
        .ok_or_else(|| "MP4 track insertion offset overflow".to_owned())?;
    let mut output = Vec::with_capacity(moov.len() + edts.len());
    output.extend_from_slice(&moov[..insert_at]);
    output.extend_from_slice(&edts);
    output.extend_from_slice(&moov[insert_at..]);

    let new_track_size = trak_box
        .size
        .checked_add(edts.len())
        .ok_or_else(|| "MP4 track size overflow".to_owned())?;
    let new_moov_size = output.len();
    write_box_size(&mut output, trak_box, new_track_size)?;
    write_box_size(&mut output, moov_box, new_moov_size)?;
    write_duration(
        &mut output,
        mvhd.duration_offset,
        mvhd.duration_width,
        movie_duration,
    )?;
    write_duration(
        &mut output,
        tkhd_duration_offset,
        tkhd_duration_width,
        movie_duration,
    )?;

    let duration_ms = scale_floor(movie_duration, 1_000, mvhd.timescale)?;
    if duration_ms == 0 {
        return Err("Trimmed MP4 duration rounds down to zero milliseconds".to_owned());
    }
    Ok(TrimmedMoov {
        bytes: output,
        duration_ms,
    })
}

fn is_video_track(bytes: &[u8], children: &[BoxInfo]) -> Option<BoxInfo> {
    let mdia = *children.iter().find(|item| item.kind == *b"mdia")?;
    let media = child_boxes(bytes, mdia, 0)?;
    let hdlr = media.iter().find(|item| item.kind == *b"hdlr")?;
    let handler = hdlr.start + hdlr.header_len + 8;
    (bytes.get(handler..handler + 4)? == b"vide").then_some(mdia)
}

fn child_boxes(bytes: &[u8], parent: BoxInfo, fields_len: usize) -> Option<Vec<BoxInfo>> {
    let start = parent.start + parent.header_len + fields_len;
    parse_boxes(bytes, start, parent.start + parent.size).ok()
}

/// Adds the `colr` box that tells players the H.264 video is BT.709 studio
/// range. Some encoders cannot write this inside the stream, and players guess
/// from the picture size when nothing states it. Returns `None`, leaving the
/// file as it was, when the layout is not the expected one or a `colr` exists.
fn declare_bt709(moov: &[u8]) -> Option<Vec<u8>> {
    const STSD_FIELDS: usize = 8;
    const VISUAL_SAMPLE_ENTRY_FIELDS: usize = 78;

    let root = *parse_boxes(moov, 0, moov.len()).ok()?.first()?;
    let (track, mdia) = child_boxes(moov, root, 0)?
        .into_iter()
        .filter(|item| item.kind == *b"trak")
        .find_map(|track| Some((track, is_video_track(moov, &child_boxes(moov, track, 0)?)?)))?;
    let mut parents = vec![root, track, mdia];
    for kind in [*b"minf", *b"stbl", *b"stsd"] {
        let children = child_boxes(moov, *parents.last()?, 0)?;
        parents.push(*children.iter().find(|item| item.kind == kind)?);
    }
    let entries = child_boxes(moov, *parents.last()?, STSD_FIELDS)?;
    let [entry] = entries.as_slice() else {
        return None;
    };
    if entry.kind != *b"avc1"
        || child_boxes(moov, *entry, VISUAL_SAMPLE_ENTRY_FIELDS)?
            .iter()
            .any(|item| item.kind == *b"colr")
    {
        return None;
    }
    parents.push(*entry);

    // Primaries, transfer, and matrix 1 (BT.709), then the full-range bit off.
    let mut color = Vec::with_capacity(19);
    color.extend_from_slice(&19_u32.to_be_bytes());
    color.extend_from_slice(b"colrnclx");
    color.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0]);

    let insert_at = entry.start + entry.size;
    let mut output = Vec::with_capacity(moov.len() + color.len());
    output.extend_from_slice(&moov[..insert_at]);
    output.extend_from_slice(&color);
    output.extend_from_slice(&moov[insert_at..]);
    // Every parent starts before the insertion point, so its offset is valid.
    for parent in parents {
        write_box_size(&mut output, parent, parent.size + color.len()).ok()?;
    }
    Some(output)
}

/// Applies a presentation-time trim to the single video track of a finalized
/// MP4 whose `moov` box is at EOF. Audio tracks are left at their clip-relative
/// timestamps; compressed samples and media durations are unchanged. The video
/// track is also marked as BT.709, the standard used by clipzy's conversion.
pub fn trim_presentation_range(
    path: &Path,
    media_start_100ns: u64,
    requested_duration_100ns: u64,
) -> Result<u64, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("Could not open finalized MP4 for precise trimming: {error}"))?;
    let file_len = file
        .metadata()
        .map_err(|error| format!("Could not inspect finalized MP4: {error}"))?
        .len();

    let mut offset = 0u64;
    let mut moov: Option<(u64, u64, usize)> = None;
    let mut mdat_count = 0usize;
    while offset < file_len {
        if file_len - offset < 8 {
            return Err("Final MP4 has a truncated top-level box header".to_owned());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| format!("Could not seek within finalized MP4: {error}"))?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header[..8])
            .map_err(|error| format!("Could not read finalized MP4 box header: {error}"))?;
        let size32 = u32::from_be_bytes(header[..4].try_into().expect("four bytes"));
        let kind: [u8; 4] = header[4..8].try_into().expect("four-byte box type");
        let (size, header_len) = match size32 {
            0 => (file_len - offset, 8u64),
            1 => {
                if file_len - offset < 16 {
                    return Err("Final MP4 has a truncated extended box header".to_owned());
                }
                file.read_exact(&mut header[8..16])
                    .map_err(|error| format!("Could not read extended MP4 box header: {error}"))?;
                (
                    u64::from_be_bytes(header[8..16].try_into().expect("eight bytes")),
                    16u64,
                )
            }
            value => (u64::from(value), 8u64),
        };
        if size < header_len || size > file_len - offset {
            return Err("Final MP4 contains an invalid top-level box size".to_owned());
        }
        if kind == *b"moof" {
            return Err("Fragmented MP4 is not supported for precise trimming".to_owned());
        }
        if kind == *b"mdat" {
            mdat_count += 1;
        }
        if kind == *b"moov" {
            if moov.is_some() {
                return Err("Final MP4 contains multiple movie metadata boxes".to_owned());
            }
            moov = Some((offset, size, header_len as usize));
        }
        offset = offset
            .checked_add(size)
            .ok_or_else(|| "Final MP4 top-level box offset overflow".to_owned())?;
    }

    if mdat_count != 1 {
        return Err(
            "Precise trimming currently requires exactly one MP4 media-data box".to_owned(),
        );
    }
    let (moov_offset, moov_size, moov_header_len) =
        moov.ok_or_else(|| "Final MP4 is missing its movie metadata box".to_owned())?;
    let moov_end = moov_offset
        .checked_add(moov_size)
        .ok_or_else(|| "MP4 movie metadata bounds overflow".to_owned())?;
    if moov_end != file_len {
        return Err("Precise trimming requires the MP4 movie metadata box at EOF".to_owned());
    }
    if moov_size > MAX_MOOV_BYTES {
        return Err("Final MP4 movie metadata exceeds the safe 128 MiB limit".to_owned());
    }
    let moov_len = usize::try_from(moov_size)
        .map_err(|_| "Final MP4 movie metadata is too large for this process".to_owned())?;
    let mut moov_bytes = vec![0u8; moov_len];
    file.seek(SeekFrom::Start(moov_offset))
        .map_err(|error| format!("Could not seek to MP4 movie metadata: {error}"))?;
    file.read_exact(&mut moov_bytes)
        .map_err(|error| format!("Could not read MP4 movie metadata: {error}"))?;
    if moov_bytes.len() < moov_header_len {
        return Err("MP4 movie metadata header is truncated".to_owned());
    }

    let mut trimmed = trim_moov(&moov_bytes, media_start_100ns, requested_duration_100ns)?;
    match declare_bt709(&trimmed.bytes) {
        Some(bytes) => trimmed.bytes = bytes,
        None => tracing::debug!("MP4 color description was not added; keeping the file as is"),
    }
    let new_file_len = moov_offset
        .checked_add(trimmed.bytes.len() as u64)
        .ok_or_else(|| "Trimmed MP4 file size overflow".to_owned())?;
    file.seek(SeekFrom::Start(moov_offset))
        .map_err(|error| format!("Could not seek to write trimmed MP4 metadata: {error}"))?;
    file.write_all(&trimmed.bytes)
        .map_err(|error| format!("Could not write precise MP4 edit list: {error}"))?;
    file.set_len(new_file_len)
        .map_err(|error| format!("Could not finalize precise MP4 file size: {error}"))?;
    file.flush()
        .map_err(|error| format!("Could not flush precise MP4 metadata: {error}"))?;

    Ok(trimmed.duration_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap();
        let mut result = Vec::with_capacity(size as usize);
        result.extend_from_slice(&size.to_be_bytes());
        result.extend_from_slice(kind);
        result.extend_from_slice(payload);
        result
    }

    fn full_box_payload(version: u8, body_len: usize) -> Vec<u8> {
        let mut value = vec![0u8; body_len];
        value[0] = version;
        value
    }

    fn synthetic_moov(media_duration: u32) -> Vec<u8> {
        let mut mvhd = full_box_payload(0, 100);
        mvhd[12..16].copy_from_slice(&60_000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&media_duration.to_be_bytes());
        let mvhd = box_bytes(b"mvhd", &mvhd);

        let mut tkhd = full_box_payload(0, 84);
        tkhd[20..24].copy_from_slice(&media_duration.to_be_bytes());
        let tkhd = box_bytes(b"tkhd", &tkhd);

        let mut mdhd = full_box_payload(0, 24);
        mdhd[12..16].copy_from_slice(&60_000u32.to_be_bytes());
        mdhd[16..20].copy_from_slice(&media_duration.to_be_bytes());
        let mdhd = box_bytes(b"mdhd", &mdhd);

        let mut hdlr = vec![0u8; 24];
        hdlr[8..12].copy_from_slice(b"vide");
        let hdlr = box_bytes(b"hdlr", &hdlr);
        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&mdhd);
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&box_bytes(b"minf", &[]));
        let mdia = box_bytes(b"mdia", &mdia_payload);

        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&tkhd);
        trak_payload.extend_from_slice(&mdia);
        let trak = box_bytes(b"trak", &trak_payload);

        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&trak);
        box_bytes(b"moov", &moov_payload)
    }

    fn synthetic_audio_track(media_duration: u32) -> Vec<u8> {
        let mut tkhd = full_box_payload(0, 84);
        tkhd[20..24].copy_from_slice(&media_duration.to_be_bytes());
        let tkhd = box_bytes(b"tkhd", &tkhd);

        let mut mdhd = full_box_payload(0, 24);
        mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        mdhd[16..20].copy_from_slice(&media_duration.to_be_bytes());
        let mdhd = box_bytes(b"mdhd", &mdhd);

        let mut hdlr = vec![0u8; 24];
        hdlr[8..12].copy_from_slice(b"soun");
        let hdlr = box_bytes(b"hdlr", &hdlr);
        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&mdhd);
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&box_bytes(b"minf", &[]));
        let mdia = box_bytes(b"mdia", &mdia_payload);
        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&tkhd);
        trak_payload.extend_from_slice(&mdia);
        box_bytes(b"trak", &trak_payload)
    }

    fn synthetic_moov_with_audio(video_duration: u32, audio_duration: u32) -> Vec<u8> {
        let video = synthetic_moov(video_duration);
        let top_level_boxes = parse_boxes(&video, 0, video.len()).unwrap();
        let moov = exactly_one_box(&top_level_boxes, *b"moov", "movie box").unwrap();
        let payload_start = moov.start + moov.header_len;
        let payload_end = moov.start + moov.size;
        let mut payload = video[payload_start..payload_end].to_vec();
        payload.extend_from_slice(&synthetic_audio_track(audio_duration));
        box_bytes(b"moov", &payload)
    }

    #[test]
    fn trims_only_the_video_track_when_independent_audio_tracks_exist() {
        let original = synthetic_moov_with_audio(1_847_324, 1_800_000);
        let trimmed = trim_moov(&original, 8_000_000, 300_000_000).unwrap();
        assert_eq!(trimmed.duration_ms, 29_988);

        let boxes = parse_boxes(&trimmed.bytes, 8, trimmed.bytes.len()).unwrap();
        let tracks: Vec<_> = boxes.iter().filter(|item| item.kind == *b"trak").collect();
        assert_eq!(tracks.len(), 2);
        let mut video_found = false;
        let mut audio_found = false;
        for track in tracks {
            let track_boxes = parse_boxes(
                &trimmed.bytes,
                track.start + track.header_len,
                track.start + track.size,
            )
            .unwrap();
            let mdia = exactly_one_box(&track_boxes, *b"mdia", "media information").unwrap();
            let media_boxes = parse_boxes(
                &trimmed.bytes,
                mdia.start + mdia.header_len,
                mdia.start + mdia.size,
            )
            .unwrap();
            let hdlr = exactly_one_box(&media_boxes, *b"hdlr", "handler").unwrap();
            let handler_offset = hdlr.start + hdlr.header_len + 8;
            let handler = &trimmed.bytes[handler_offset..handler_offset + 4];
            if handler == &b"vide"[..] {
                video_found = true;
                assert!(track_boxes.iter().any(|item| item.kind == *b"edts"));
            } else if handler == &b"soun"[..] {
                audio_found = true;
                assert!(!track_boxes.iter().any(|item| item.kind == *b"edts"));
                let tkhd = exactly_one_box(&track_boxes, *b"tkhd", "audio track header").unwrap();
                let (offset, _) = parse_track_header_duration(&trimmed.bytes, tkhd).unwrap();
                assert_eq!(
                    read_u32(&trimmed.bytes, offset, "audio track duration").unwrap(),
                    1_800_000
                );
            }
        }
        assert!(video_found && audio_found);
    }

    #[test]
    fn rejects_fields_that_escape_their_child_box() {
        let item = BoxInfo {
            kind: *b"mvhd",
            start: 0,
            size: 16,
            header_len: 8,
        };
        assert!(ensure_field_in_box(item, 12, 5, "test field").is_err());
        assert!(ensure_field_in_box(item, 7, 1, "test field").is_err());
        assert!(ensure_field_in_box(item, 12, 4, "test field").is_ok());
    }

    #[test]
    fn trims_presentation_without_shortening_media_decode_timeline() {
        let original = synthetic_moov(1_847_324);
        let trimmed = trim_moov(&original, 8_000_000, 300_000_000).unwrap();
        assert_eq!(trimmed.duration_ms, 29_988);

        let boxes = parse_boxes(&trimmed.bytes, 8, trimmed.bytes.len()).unwrap();
        let mvhd = exactly_one_box(&boxes, *b"mvhd", "movie header").unwrap();
        assert_eq!(
            parse_time_header(&trimmed.bytes, mvhd, "movie header")
                .unwrap()
                .duration,
            1_799_324
        );
        let trak = exactly_one_box(&boxes, *b"trak", "track").unwrap();
        let trak_boxes = parse_boxes(
            &trimmed.bytes,
            trak.start + trak.header_len,
            trak.start + trak.size,
        )
        .unwrap();
        let tkhd = exactly_one_box(&trak_boxes, *b"tkhd", "track header").unwrap();
        let (tkhd_duration_offset, tkhd_duration_width) =
            parse_track_header_duration(&trimmed.bytes, tkhd).unwrap();
        assert_eq!(tkhd_duration_width, 4);
        assert_eq!(
            read_u32(&trimmed.bytes, tkhd_duration_offset, "track duration").unwrap(),
            1_799_324
        );
        let edts = exactly_one_box(&trak_boxes, *b"edts", "edit list container").unwrap();
        let edts_boxes = parse_boxes(
            &trimmed.bytes,
            edts.start + edts.header_len,
            edts.start + edts.size,
        )
        .unwrap();
        let elst = exactly_one_box(&edts_boxes, *b"elst", "edit list").unwrap();
        let payload = elst.start + elst.header_len;
        assert_eq!(trimmed.bytes[payload], 1);
        assert_eq!(
            read_u32(&trimmed.bytes, payload + 4, "edit entry count").unwrap(),
            1
        );
        assert_eq!(
            read_u64(&trimmed.bytes, payload + 8, "edit duration").unwrap(),
            1_799_324
        );
        assert_eq!(
            read_u64(&trimmed.bytes, payload + 16, "edit media time").unwrap(),
            48_000
        );

        // The mdhd media duration is intentionally untouched; decoder preroll
        // remains available even though the movie/track presentation is shorter.
        let mdia = exactly_one_box(&trak_boxes, *b"mdia", "media information").unwrap();
        let media_boxes = parse_boxes(
            &trimmed.bytes,
            mdia.start + mdia.header_len,
            mdia.start + mdia.size,
        )
        .unwrap();
        let mdhd = exactly_one_box(&media_boxes, *b"mdhd", "media header").unwrap();
        let mdhd_time = parse_time_header(&trimmed.bytes, mdhd, "media header").unwrap();
        assert_eq!(mdhd_time.duration, 1_847_324);
    }

    #[test]
    fn rejects_zero_duration_and_existing_edit_lists() {
        let original = synthetic_moov(1_847_324);
        assert!(trim_moov(&original, 0, 0).is_err());

        let trimmed = trim_moov(&original, 0, 100_000_000).unwrap();
        let boxes = parse_boxes(&trimmed.bytes, 8, trimmed.bytes.len()).unwrap();
        let trak = exactly_one_box(&boxes, *b"trak", "track").unwrap();
        let mut track_payload =
            trimmed.bytes[trak.start + trak.header_len..trak.start + trak.size].to_vec();
        track_payload.extend_from_slice(&box_bytes(b"edts", &[]));
        let replacement_trak = box_bytes(b"trak", &track_payload);
        let mut payload = Vec::new();
        for item in &boxes {
            if item.kind == *b"trak" {
                payload.extend_from_slice(&replacement_trak);
            } else {
                payload.extend_from_slice(&trimmed.bytes[item.start..item.start + item.size]);
            }
        }
        let with_edit = box_bytes(b"moov", &payload);
        assert!(trim_moov(&with_edit, 0, 100_000_000).is_err());
    }

    #[test]
    fn zero_start_keeps_the_following_gop_window_without_preroll() {
        let original = synthetic_moov(1_847_324);
        let trimmed = trim_moov(&original, 0, 300_000_000).unwrap();
        assert_eq!(trimmed.duration_ms, 30_000);

        let boxes = parse_boxes(&trimmed.bytes, 8, trimmed.bytes.len()).unwrap();
        let trak = exactly_one_box(&boxes, *b"trak", "track").unwrap();
        let track_boxes = parse_boxes(
            &trimmed.bytes,
            trak.start + trak.header_len,
            trak.start + trak.size,
        )
        .unwrap();
        let edts = exactly_one_box(&track_boxes, *b"edts", "edit list container").unwrap();
        let edit_boxes = parse_boxes(
            &trimmed.bytes,
            edts.start + edts.header_len,
            edts.start + edts.size,
        )
        .unwrap();
        let elst = exactly_one_box(&edit_boxes, *b"elst", "edit list").unwrap();
        let media_time = read_u64(
            &trimmed.bytes,
            elst.start + elst.header_len + 16,
            "edit media time",
        )
        .unwrap();
        assert_eq!(media_time, 0);
    }

    #[test]
    fn writes_edit_list_into_a_finalized_mp4_with_moov_at_eof() {
        let mut mp4 = box_bytes(b"ftyp", b"isom\0\0\0\0isom");
        mp4.extend_from_slice(&box_bytes(b"mdat", &[1, 2, 3, 4]));
        mp4.extend_from_slice(&synthetic_moov(1_847_324));

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mp4");
        std::fs::write(&path, &mp4).unwrap();

        let duration_ms = trim_presentation_range(&path, 8_000_000, 300_000_000).unwrap();
        assert_eq!(duration_ms, 29_988);

        let updated = std::fs::read(&path).unwrap();
        assert!(updated.len() > mp4.len());
        let top_level = parse_boxes(&updated, 0, updated.len()).unwrap();
        assert_eq!(top_level.len(), 3);
        assert_eq!(top_level[2].kind, *b"moov");
        assert_eq!(top_level[2].start + top_level[2].size, updated.len());

        let movie_boxes = parse_boxes(
            &updated,
            top_level[2].start + top_level[2].header_len,
            top_level[2].start + top_level[2].size,
        )
        .unwrap();
        let trak = exactly_one_box(&movie_boxes, *b"trak", "track").unwrap();
        let track_boxes = parse_boxes(
            &updated,
            trak.start + trak.header_len,
            trak.start + trak.size,
        )
        .unwrap();
        assert_eq!(
            exactly_one_box(&track_boxes, *b"edts", "edit list container")
                .unwrap()
                .kind,
            *b"edts"
        );
    }

    #[test]
    fn declares_bt709_once_inside_the_video_sample_entry() {
        let mut entry = vec![0_u8; 78];
        entry.extend_from_slice(&box_bytes(b"avcC", &[1, 2, 3]));
        let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
        stsd.extend_from_slice(&box_bytes(b"avc1", &entry));
        let mut stbl = box_bytes(b"stsd", &stsd);
        stbl.extend_from_slice(&box_bytes(b"stts", &[7; 8]));
        let minf = box_bytes(b"minf", &box_bytes(b"stbl", &stbl));

        // Rebuild the synthetic track around a complete sample description.
        let mut hdlr = vec![0_u8; 24];
        hdlr[8..12].copy_from_slice(b"vide");
        let mdia = box_bytes(b"mdia", &[box_bytes(b"hdlr", &hdlr), minf].concat());
        let tracks = [synthetic_audio_track(100), box_bytes(b"trak", &mdia)].concat();
        let original = box_bytes(b"moov", &tracks);

        let updated = declare_bt709(&original).unwrap();
        assert_eq!(updated.len(), original.len() + 19);
        let position = updated.windows(4).position(|part| part == b"colr").unwrap();
        assert_eq!(&updated[position - 4..position], [0, 0, 0, 19]);
        assert_eq!(
            &updated[position + 4..position + 15],
            b"nclx\0\x01\0\x01\0\x01\0"
        );
        // Sizes stay consistent: a second pass walks the tree and finds it.
        assert!(declare_bt709(&updated).is_none());
        assert!(parse_boxes(&updated, 8, updated.len()).is_ok());
        let removed = [&updated[..position - 4], &updated[position + 15..]].concat();
        assert_eq!(removed.len(), original.len());
    }

    #[test]
    fn incomplete_metadata_is_left_without_a_color_box() {
        assert!(declare_bt709(&synthetic_moov(1_000)).is_none());
        assert!(declare_bt709(&[]).is_none());
    }

    #[test]
    fn rejects_media_start_outside_available_track() {
        let original = synthetic_moov(600_000);
        assert!(trim_moov(&original, 110_000_000, 10_000_000).is_err());
    }
}
