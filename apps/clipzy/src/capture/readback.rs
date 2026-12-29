//! Copies GPU images to system memory without waiting for the GPU.
//!
//! Used when the encoder cannot read the GPU surfaces directly. Each copy goes to
//! a small ring of staging textures and is read a few frames later.

use std::{
    collections::VecDeque,
    mem::size_of,
    slice,
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

use rayon::prelude::*;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11Texture2D,
};

use super::CaptureStats;
use crate::nv12_buffer::PooledNv12Buffer;

// Copies in progress: enough for a short stall. At 4K each one takes 32 MiB.
pub(super) const READBACK_RING_CAPACITY_1080P: usize = 6;
pub(super) const READBACK_RING_CAPACITY_HIGH_RES: usize = 3;

pub(super) fn readback_ring_capacity(width: u32, height: u32) -> usize {
    if width <= 1920 && height <= 1080 {
        READBACK_RING_CAPACITY_1080P
    } else {
        READBACK_RING_CAPACITY_HIGH_RES
    }
}

/// Without a graphics card these copies use ordinary memory, so keep fewer.
fn warp_readback_ring_capacity(width: u32, height: u32) -> usize {
    if width <= 1920 && height <= 1080 {
        3
    } else if width <= 2560 && height <= 1440 {
        2
    } else {
        // A single 4K BGRA staging surface is already about 31.6 MiB. WARP
        // runs this path in system memory, so avoid multiplying that footprint.
        1
    }
}

fn should_flush_readback_commands(
    warp_device: bool,
    pending_count: usize,
    free_slots: usize,
) -> bool {
    // A still screen may never send another image, so without a graphics card even
    // the first copy must be sent right away. Otherwise small groups are cheaper.
    warp_device || pending_count >= 2 || free_slots == 0
}

pub(super) fn readback_ring_capacity_for_device(
    width: u32,
    height: u32,
    warp_device: bool,
) -> usize {
    if warp_device {
        warp_readback_ring_capacity(width, height)
    } else {
        readback_ring_capacity(width, height)
    }
}

/// Timestamp metadata for a copy submitted to the GPU but not yet ready to map.
struct PendingReadback {
    source_timestamp_100ns: i64,
    duration_100ns: i64,
    queued_at: Instant,
    discard: bool,
}

/// Measures how long the graphics card takes to copy an image. Capture works the
/// same without it.
struct GpuCopyTimingQueries {
    disjoint: ID3D11Query,
    start_timestamp: ID3D11Query,
    end_timestamp: ID3D11Query,
}

impl GpuCopyTimingQueries {
    fn new(device: &ID3D11Device, slot_index: usize) -> Result<Self, String> {
        fn create(
            device: &ID3D11Device,
            query_type: D3D11_QUERY,
            slot_index: usize,
            label: &str,
        ) -> Result<ID3D11Query, String> {
            let desc = D3D11_QUERY_DESC {
                Query: query_type,
                MiscFlags: 0,
            };
            let mut query = None;
            unsafe { device.CreateQuery(&desc, Some(&mut query)) }.map_err(|error| {
                format!(
                    "Could not allocate D3D11 {label} query for readback slot {slot_index}: {error}"
                )
            })?;
            query.ok_or_else(|| {
                format!("D3D11 returned no {label} query for readback slot {slot_index}")
            })
        }

        Ok(Self {
            disjoint: create(
                device,
                D3D11_QUERY_TIMESTAMP_DISJOINT,
                slot_index,
                "TIMESTAMP_DISJOINT",
            )?,
            start_timestamp: create(device, D3D11_QUERY_TIMESTAMP, slot_index, "start TIMESTAMP")?,
            end_timestamp: create(device, D3D11_QUERY_TIMESTAMP, slot_index, "end TIMESTAMP")?,
        })
    }
}

/// Convert GPU timestamp ticks to nanoseconds only when the interval and
/// frequency have already been validated by the matching disjoint query.
fn gpu_timestamp_delta_to_ns(start: u64, end: u64, frequency_hz: u64) -> Option<u64> {
    if frequency_hz == 0 || end < start {
        return None;
    }
    let elapsed_ticks = u128::from(end - start);
    let elapsed_ns = elapsed_ticks.checked_mul(1_000_000_000)? / u128::from(frequency_hz);
    u64::try_from(elapsed_ns).ok()
}

/// Copies an NV12 image without the padding that the driver adds to each row.
fn pack_nv12_rows(
    mapped: &[u8],
    row_pitch: u32,
    width: u32,
    height: u32,
) -> Result<PooledNv12Buffer, String> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "NV12 readback requires non-zero even dimensions; received {width}x{height}"
        ));
    }
    if row_pitch < width {
        return Err(format!(
            "Mapped NV12 row pitch ({row_pitch}) is smaller than frame width ({width})"
        ));
    }
    let rows = height as usize + height as usize / 2;
    let source_len = (row_pitch as usize)
        .checked_mul(rows)
        .ok_or_else(|| "Mapped NV12 frame size overflow".to_owned())?;
    if mapped.len() < source_len {
        return Err(format!(
            "Mapped NV12 surface is truncated: expected at least {source_len} bytes, received {}",
            mapped.len()
        ));
    }
    let packed_row_bytes = width as usize;
    let output_len = packed_row_bytes
        .checked_mul(rows)
        .ok_or_else(|| "Packed NV12 frame size overflow".to_owned())?;
    let mut packed = PooledNv12Buffer::acquire(output_len);
    for row in 0..rows {
        let source_start = row * row_pitch as usize;
        let destination_start = row * packed_row_bytes;
        packed.as_mut_slice()[destination_start..destination_start + packed_row_bytes]
            .copy_from_slice(&mapped[source_start..source_start + packed_row_bytes]);
    }
    Ok(packed)
}

pub(super) struct ReadbackSlot {
    texture: ID3D11Texture2D,
    completion_query: ID3D11Query,
    gpu_timing: Option<GpuCopyTimingQueries>,
    pending: Option<PendingReadback>,
}

pub(super) struct ReadbackFrame {
    pub(super) source_timestamp_100ns: i64,
    pub(super) duration_100ns: i64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) row_pitch: u32,
    pub(super) bgra: Option<Arc<Vec<u8>>>,
    pub(super) nv12: Option<Arc<PooledNv12Buffer>>,
}

pub(super) enum ReadbackPoll {
    NotReady,
    Discarded,
    Frame(ReadbackFrame),
}

/// Bilinearly resizes a BGRA frame in system memory. This is used only when
/// WGC must run on WARP and the D3D11 video processor is unavailable.
pub(super) fn resize_bgra_bilinear(
    source: &[u8],
    source_pitch: u32,
    source_width: u32,
    source_height: u32,
    output_width: u32,
    output_height: u32,
) -> Result<(Vec<u8>, u32), String> {
    if source_width == 0 || source_height == 0 || output_width == 0 || output_height == 0 {
        return Err("CPU BGRA scaler requires non-zero source and output dimensions".to_owned());
    }
    let source_row_bytes = (source_width as usize)
        .checked_mul(4)
        .ok_or_else(|| "CPU BGRA scaler source row size overflow".to_owned())?;
    let source_pitch = source_pitch as usize;
    if source_pitch < source_row_bytes {
        return Err(format!(
            "CPU BGRA scaler source pitch {source_pitch} is smaller than row bytes {source_row_bytes}"
        ));
    }
    let source_required = source_pitch
        .checked_mul(source_height as usize)
        .ok_or_else(|| "CPU BGRA scaler source buffer size overflow".to_owned())?;
    if source.len() < source_required {
        return Err(format!(
            "CPU BGRA scaler source is truncated: {} bytes available, {source_required} required",
            source.len()
        ));
    }
    let output_pitch = output_width
        .checked_mul(4)
        .ok_or_else(|| "CPU BGRA scaler output row size overflow".to_owned())?;
    let output_len = (output_pitch as usize)
        .checked_mul(output_height as usize)
        .ok_or_else(|| "CPU BGRA scaler output buffer size overflow".to_owned())?;
    let mut output = vec![0_u8; output_len];

    let source_width_f = source_width as f32;
    let source_height_f = source_height as f32;
    let scale_x = source_width_f / output_width as f32;
    let scale_y = source_height_f / output_height as f32;
    let last_source_x = source_width.saturating_sub(1) as f32;
    let last_source_y = source_height.saturating_sub(1) as f32;

    output
        .par_chunks_mut(output_pitch as usize)
        .enumerate()
        .for_each(|(output_y, destination_row)| {
            let source_y = ((output_y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, last_source_y);
            let y0 = source_y.floor() as usize;
            let y1 = (y0 + 1).min(source_height as usize - 1);
            let fy = source_y - y0 as f32;
            let row0 = y0 * source_pitch;
            let row1 = y1 * source_pitch;

            for output_x in 0..output_width as usize {
                let source_x = ((output_x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, last_source_x);
                let x0 = source_x.floor() as usize;
                let x1 = (x0 + 1).min(source_width as usize - 1);
                let fx = source_x - x0 as f32;
                let p00 = row0 + x0 * 4;
                let p10 = row0 + x1 * 4;
                let p01 = row1 + x0 * 4;
                let p11 = row1 + x1 * 4;
                let destination = output_x * 4;

                for channel in 0..4 {
                    let top = source[p00 + channel] as f32 * (1.0 - fx)
                        + source[p10 + channel] as f32 * fx;
                    let bottom = source[p01 + channel] as f32 * (1.0 - fx)
                        + source[p11 + channel] as f32 * fx;
                    destination_row[destination + channel] =
                        (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
                }
            }
        });

    Ok((output, output_pitch))
}

/// Ring of staging textures. An image is read only once its copy has finished.
pub(super) struct ReusableStagingReadback {
    context: ID3D11DeviceContext,
    slots: Vec<ReadbackSlot>,
    pending_order: VecDeque<usize>,
    free_slots: VecDeque<usize>,
    pub(super) width: u32,
    pub(super) height: u32,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    warp_device: bool,
}

impl ReusableStagingReadback {
    pub(super) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_desc: &D3D11_TEXTURE2D_DESC,
        warp_device: bool,
    ) -> Result<Self, String> {
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: source_desc.Width,
            Height: source_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: source_desc.Format,
            SampleDesc: source_desc.SampleDesc,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let query_desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let capacity =
            readback_ring_capacity_for_device(source_desc.Width, source_desc.Height, warp_device);
        let mut slots = Vec::with_capacity(capacity);
        for index in 0..capacity {
            let mut texture = None;
            unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut texture)) }.map_err(
                |error| format!("Could not allocate D3D11 readback texture {index}: {error}"),
            )?;
            let texture = texture.ok_or_else(|| {
                format!("D3D11 returned no staging texture for readback slot {index}")
            })?;
            let mut query = None;
            unsafe { device.CreateQuery(&query_desc, Some(&mut query)) }.map_err(|error| {
                format!("Could not allocate D3D11 EVENT query {index}: {error}")
            })?;
            let completion_query = query.ok_or_else(|| {
                format!("D3D11 returned no EVENT query for readback slot {index}")
            })?;
            let gpu_timing = if warp_device {
                // These measurements mean nothing without a graphics card.
                None
            } else {
                match GpuCopyTimingQueries::new(device, index) {
                    Ok(queries) => Some(queries),
                    Err(error) => {
                        tracing::warn!(
                            slot = index,
                            %error,
                            "Cannot measure how long the graphics card takes to copy"
                        );
                        None
                    }
                }
            };
            slots.push(ReadbackSlot {
                texture,
                completion_query,
                gpu_timing,
                pending: None,
            });
        }

        Ok(Self {
            context: context.clone(),
            slots,
            pending_order: VecDeque::new(),
            free_slots: (0..capacity).collect(),
            width: source_desc.Width,
            height: source_desc.Height,
            format: source_desc.Format,
            warp_device,
        })
    }

    pub(super) fn matches(&self, desc: &D3D11_TEXTURE2D_DESC) -> bool {
        self.width == desc.Width && self.height == desc.Height && self.format == desc.Format
    }

    pub(super) fn capacity(&self) -> usize {
        self.slots.len()
    }

    pub(super) fn pending_len(&self) -> usize {
        self.pending_order.len()
    }

    pub(super) fn gpu_timing_slots_available(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.gpu_timing.is_some())
            .count()
    }

    pub(super) fn has_free_slot(&self) -> bool {
        !self.free_slots.is_empty()
    }

    pub(super) fn enqueue_copy(
        &mut self,
        source: &ID3D11Texture2D,
        source_timestamp_100ns: i64,
        duration_100ns: i64,
    ) -> Result<bool, String> {
        let Some(index) = self.free_slots.pop_front() else {
            return Ok(false);
        };
        let slot = &mut self.slots[index];
        unsafe {
            if let Some(timing) = &slot.gpu_timing {
                self.context.Begin(&timing.disjoint);
                self.context.End(&timing.start_timestamp);
            }
            self.context.CopyResource(&slot.texture, source);
            if let Some(timing) = &slot.gpu_timing {
                self.context.End(&timing.end_timestamp);
                self.context.End(&timing.disjoint);
            }
            self.context.End(&slot.completion_query);
        }
        slot.pending = Some(PendingReadback {
            source_timestamp_100ns,
            duration_100ns,
            queued_at: Instant::now(),
            discard: false,
        });
        self.pending_order.push_back(index);

        // Never waits for the graphics card. See `should_flush_readback_commands`.
        if should_flush_readback_commands(
            self.warp_device,
            self.pending_order.len(),
            self.free_slots.len(),
        ) {
            unsafe { self.context.Flush() };
        }
        Ok(true)
    }

    pub(super) fn poll_completed(&mut self, stats: &CaptureStats) -> Result<ReadbackPoll, String> {
        let Some(&index) = self.pending_order.front() else {
            return Ok(ReadbackPoll::NotReady);
        };
        let mut completed = 0_i32;
        unsafe {
            self.context.GetData(
                &self.slots[index].completion_query,
                Some((&mut completed as *mut i32).cast()),
                size_of::<i32>() as u32,
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
            )
        }
        .map_err(|error| format!("Could not poll D3D11 readback EVENT query: {error}"))?;
        if completed == 0 {
            return Ok(ReadbackPoll::NotReady);
        }
        // Timestamp when the CPU first observes the EVENT query as complete.
        // This is queue-age/polling delay, not GPU execution duration.
        let observed_ready_at = Instant::now();
        let gpu_copy_duration_ns = self.slots[index]
            .gpu_timing
            .as_ref()
            .and_then(|timing| self.read_gpu_copy_duration_ns(timing));
        let gpu_timing_was_available = self.slots[index].gpu_timing.is_some();

        let pending = self.slots[index]
            .pending
            .take()
            .ok_or_else(|| "D3D11 readback ring lost pending frame metadata".to_owned())?;
        self.pending_order.pop_front();
        if pending.discard {
            self.free_slots.push_back(index);
            return Ok(ReadbackPoll::Discarded);
        }

        let warp_readback_started = self.warp_device.then(Instant::now);
        let map_started = Instant::now();
        let texture = &self.slots[index].texture;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if let Err(error) = unsafe {
            self.context.Map(
                texture,
                0,
                D3D11_MAP_READ,
                0,
                Some(&mut mapped as *mut D3D11_MAPPED_SUBRESOURCE),
            )
        } {
            self.free_slots.push_back(index);
            return Err(format!(
                "Could not map completed D3D11 staging texture: {error}"
            ));
        }
        CaptureStats::record_duration(
            &stats.readback_map_ns_total,
            &stats.readback_map_ns_max,
            map_started,
        );

        let copy_started = Instant::now();
        let row_pitch = mapped.RowPitch;
        let is_nv12 = self.format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
        let pixel_rows = if is_nv12 {
            self.height + self.height / 2
        } else {
            self.height
        };
        let byte_len = (row_pitch as usize)
            .checked_mul(pixel_rows as usize)
            .ok_or_else(|| "Mapped D3D11 frame size overflow".to_owned());
        let pixels_result: Result<(Option<Arc<Vec<u8>>>, Option<Arc<PooledNv12Buffer>>), String> =
            match byte_len {
                Ok(_) if mapped.pData.is_null() => {
                    Err("D3D11 mapped readback texture returned a null data pointer".to_owned())
                }
                Ok(mapped_byte_len) if is_nv12 => {
                    let source = unsafe {
                        slice::from_raw_parts(mapped.pData.cast::<u8>(), mapped_byte_len)
                    };
                    pack_nv12_rows(source, row_pitch, self.width, self.height)
                        .map(|buffer| (None, Some(Arc::new(buffer))))
                }
                Ok(length) => {
                    let bgra = unsafe {
                        slice::from_raw_parts(mapped.pData.cast::<u8>(), length).to_vec()
                    };
                    Ok((Some(Arc::new(bgra)), None))
                }
                Err(error) => Err(error),
            };
        unsafe { self.context.Unmap(texture, 0) };
        self.free_slots.push_back(index);
        CaptureStats::record_duration(
            &stats.readback_cpu_copy_ns_total,
            &stats.readback_cpu_copy_ns_max,
            copy_started,
        );
        let (bgra, nv12) = pixels_result?;

        let ready_age_ns = observed_ready_at
            .saturating_duration_since(pending.queued_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        stats
            .readback_ready_age_ns_total
            .fetch_add(ready_age_ns, Ordering::Relaxed);
        stats
            .readback_ready_age_ns_max
            .fetch_max(ready_age_ns, Ordering::Relaxed);
        if gpu_timing_was_available {
            if let Some(duration_ns) = gpu_copy_duration_ns {
                stats
                    .gpu_copy_duration_ns_total
                    .fetch_add(duration_ns, Ordering::Relaxed);
                stats
                    .gpu_copy_duration_ns_max
                    .fetch_max(duration_ns, Ordering::Relaxed);
                stats
                    .gpu_copy_timing_samples
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                stats
                    .gpu_copy_timing_invalid_samples
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        stats
            .readback_completed_frames
            .fetch_add(1, Ordering::Relaxed);
        if let Some(started) = warp_readback_started {
            CaptureStats::record_duration(
                &stats.warp_cpu_map_copy_ns_total,
                &stats.warp_cpu_map_copy_ns_max,
                started,
            );
            stats
                .warp_cpu_map_copy_frames
                .fetch_add(1, Ordering::Relaxed);
        }

        Ok(ReadbackPoll::Frame(ReadbackFrame {
            source_timestamp_100ns: pending.source_timestamp_100ns,
            duration_100ns: pending.duration_100ns,
            width: self.width & !1,
            height: self.height & !1,
            row_pitch: if is_nv12 { self.width } else { row_pitch },
            bgra,
            nv12,
        }))
    }

    fn read_gpu_copy_duration_ns(&self, timing: &GpuCopyTimingQueries) -> Option<u64> {
        let flags = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
        let mut disjoint = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        unsafe {
            self.context.GetData(
                &timing.disjoint,
                Some((&mut disjoint as *mut D3D11_QUERY_DATA_TIMESTAMP_DISJOINT).cast()),
                size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32,
                flags,
            )
        }
        .ok()?;
        if disjoint.Disjoint.as_bool() || disjoint.Frequency == 0 {
            return None;
        }

        let mut start = 0_u64;
        unsafe {
            self.context.GetData(
                &timing.start_timestamp,
                Some((&mut start as *mut u64).cast()),
                size_of::<u64>() as u32,
                flags,
            )
        }
        .ok()?;

        let mut end = 0_u64;
        unsafe {
            self.context.GetData(
                &timing.end_timestamp,
                Some((&mut end as *mut u64).cast()),
                size_of::<u64>() as u32,
                flags,
            )
        }
        .ok()?;

        gpu_timestamp_delta_to_ns(start, end, disjoint.Frequency)
    }

    pub(super) fn discard_pending_frames(&mut self) -> u64 {
        let mut discarded = 0_u64;
        for index in self.pending_order.iter().copied() {
            if let Some(pending) = self.slots[index].pending.as_mut()
                && !pending.discard
            {
                pending.discard = true;
                discarded = discarded.saturating_add(1);
            }
        }
        discarded
    }

    pub(super) fn flush(&self) {
        unsafe { self.context.Flush() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readback_ring_capacity_scales_with_capture_resolution() {
        assert_eq!(readback_ring_capacity(1920, 1080), 6);
        assert_eq!(readback_ring_capacity(1280, 720), 6);
        assert_eq!(readback_ring_capacity(2560, 1440), 3);
        assert_eq!(readback_ring_capacity(3840, 2160), 3);
        assert_eq!(readback_ring_capacity_for_device(1920, 1080, false), 6);
        assert_eq!(readback_ring_capacity_for_device(1920, 1080, true), 3);
        assert_eq!(readback_ring_capacity_for_device(2560, 1440, true), 2);
        assert_eq!(readback_ring_capacity_for_device(3840, 2160, false), 3);
        assert_eq!(readback_ring_capacity_for_device(3840, 2160, true), 1);
    }

    #[test]
    fn warp_flushes_the_first_copy_even_when_the_ring_is_not_full() {
        assert!(should_flush_readback_commands(true, 1, 2));
        assert!(should_flush_readback_commands(true, 1, 0));
        assert!(should_flush_readback_commands(true, 3, 0));
    }

    #[test]
    fn hardware_readback_retains_small_batch_flush_policy() {
        assert!(!should_flush_readback_commands(false, 1, 5));
        assert!(should_flush_readback_commands(false, 2, 4));
        assert!(should_flush_readback_commands(false, 1, 0));
    }

    #[test]
    fn nv12_readback_packs_padded_luma_and_chroma_rows() {
        // 4x2 NV12 has three rows (two Y + one interleaved UV). Simulate an
        // eight-byte D3D11 row pitch with four visible bytes per row.
        let mapped = [
            1, 2, 3, 4, 90, 91, 92, 93, 5, 6, 7, 8, 94, 95, 96, 97, 9, 10, 11, 12, 98, 99, 100, 101,
        ];
        assert_eq!(
            &*pack_nv12_rows(&mapped, 8, 4, 2).unwrap(),
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
        );
    }

    #[test]
    fn nv12_readback_rejects_invalid_dimensions_and_short_rows() {
        assert!(pack_nv12_rows(&[0; 12], 4, 3, 2).is_err());
        assert!(pack_nv12_rows(&[0; 12], 3, 4, 2).is_err());
        assert!(pack_nv12_rows(&[0; 8], 4, 4, 2).is_err());
    }

    #[test]
    fn gpu_timestamp_ticks_convert_to_nanoseconds_using_disjoint_frequency() {
        assert_eq!(
            super::gpu_timestamp_delta_to_ns(100, 200, 1_000_000_000),
            Some(100)
        );
        assert_eq!(
            super::gpu_timestamp_delta_to_ns(5_000, 15_000, 10_000_000),
            Some(1_000_000)
        );
    }

    #[test]
    fn gpu_timestamp_conversion_rejects_zero_frequency_and_regression() {
        assert_eq!(super::gpu_timestamp_delta_to_ns(100, 200, 0), None);
        assert_eq!(
            super::gpu_timestamp_delta_to_ns(200, 100, 1_000_000_000),
            None
        );
    }

    #[test]
    fn gpu_timestamp_conversion_rejects_nanosecond_overflow() {
        assert_eq!(super::gpu_timestamp_delta_to_ns(0, u64::MAX, 1), None);
    }

    #[test]
    fn cpu_bgra_scaler_handles_row_padding_and_produces_tight_rows() {
        let source_width = 4_u32;
        let source_height = 4_u32;
        let source_pitch = 20_u32; // Four padding bytes after each 16-byte row.
        let mut source = vec![0xEE; source_pitch as usize * source_height as usize];
        for y in 0..source_height as usize {
            for x in 0..source_width as usize {
                let offset = y * source_pitch as usize + x * 4;
                let value = (y * 40 + x * 10) as u8;
                source[offset..offset + 4].copy_from_slice(&[value, value, value, 255]);
            }
        }

        let (scaled, scaled_pitch) =
            resize_bgra_bilinear(&source, source_pitch, 4, 4, 2, 2).unwrap();

        assert_eq!(scaled_pitch, 8);
        assert_eq!(scaled.len(), 16);
        assert_eq!(scaled[0], 25);
        assert_eq!(scaled[4], 45);
        assert_eq!(scaled[8], 105);
        assert_eq!(scaled[12], 125);
        assert_eq!(scaled[3], 255);
    }

    #[test]
    fn cpu_bgra_scaler_rejects_truncated_input() {
        let error = resize_bgra_bilinear(&[0; 15], 16, 4, 1, 2, 2).unwrap_err();
        assert!(error.contains("truncated"));
    }

    #[test]
    fn cpu_bgra_scaler_rejects_invalid_pitch() {
        let error = resize_bgra_bilinear(&[0; 32], 12, 4, 2, 2, 2).unwrap_err();
        assert!(error.contains("smaller than row bytes"));
    }
}
