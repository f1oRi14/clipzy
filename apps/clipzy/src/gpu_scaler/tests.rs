use super::{
    pool::{GpuNv12PoolLedger, GpuSurfaceSlotState},
    scaled_output_dimensions,
};

impl GpuNv12PoolLedger {
    fn all_slots_free(&self) -> bool {
        self.states
            .iter()
            .all(|state| *state == GpuSurfaceSlotState::Free)
    }

    fn slot_is_quarantined(&self, slot: usize) -> bool {
        self.states
            .get(slot)
            .is_some_and(|state| *state == GpuSurfaceSlotState::Quarantined)
    }
}

#[test]
fn scaling_keeps_the_proportions() {
    assert_eq!(scaled_output_dimensions(1920, 1080, 720), Some((1280, 720)));
    assert_eq!(scaled_output_dimensions(1920, 1080, 480), Some((854, 480)));
}

#[test]
fn larger_monitors_are_capped_to_the_selected_height() {
    assert_eq!(
        scaled_output_dimensions(2560, 1440, 1080),
        Some((1920, 1080))
    );
    assert_eq!(scaled_output_dimensions(2560, 1440, 720), Some((1280, 720)));
    assert_eq!(
        scaled_output_dimensions(3840, 2160, 1080),
        Some((1920, 1080))
    );
}

#[test]
fn unusual_aspect_ratios_produce_even_dimensions() {
    assert_eq!(scaled_output_dimensions(1920, 1200, 720), Some((1152, 720)));
    assert_eq!(scaled_output_dimensions(1366, 768, 720), Some((1280, 720)));
    assert_eq!(scaled_output_dimensions(2560, 1080, 480), Some((1138, 480)));
    for (width, height, target) in [(1366, 768, 480), (3440, 1440, 720), (1600, 900, 480)] {
        let (scaled_width, scaled_height) =
            scaled_output_dimensions(width, height, target).unwrap();
        assert_eq!(scaled_width % 2, 0);
        assert_eq!(scaled_height % 2, 0);
    }
}

#[test]
fn no_scaling_when_the_target_is_not_smaller_than_the_monitor() {
    assert_eq!(scaled_output_dimensions(1920, 1080, 1080), None);
    assert_eq!(scaled_output_dimensions(1280, 720, 1080), None);
    assert_eq!(scaled_output_dimensions(1920, 1080, u32::MAX), None);
    assert_eq!(scaled_output_dimensions(0, 1080, 720), None);
    assert_eq!(scaled_output_dimensions(1920, 1080, 0), None);
}

#[test]
fn bounded_pool_never_acquires_more_than_its_capacity() {
    let mut pool = GpuNv12PoolLedger::new(3).unwrap();
    let first = pool.try_acquire().unwrap();
    let second = pool.try_acquire().unwrap();
    let third = pool.try_acquire().unwrap();
    assert_eq!(pool.try_acquire(), None);
    assert_ne!(first, second);
    assert_ne!(first, third);
    assert_ne!(second, third);
    assert_eq!(pool.snapshot().high_watermark, 3);
}

#[test]
fn pool_acquisition_rotates_fairly_across_released_slots() {
    let mut pool = GpuNv12PoolLedger::new(3).unwrap();
    let first = pool.try_acquire().unwrap();
    let second = pool.try_acquire().unwrap();
    let third = pool.try_acquire().unwrap();
    assert_eq!([first, second, third], [0, 1, 2]);

    for (slot, pts) in [(first, 10), (second, 20), (third, 30)] {
        pool.mark_ready(slot, pts).unwrap();
        pool.mark_submitted(slot, pts).unwrap();
        pool.release_matched_output(slot, pts).unwrap();
    }

    assert_eq!(pool.try_acquire(), Some(0));
    pool.quarantine(0).unwrap();
    assert_eq!(pool.try_acquire(), Some(1));
    pool.quarantine(1).unwrap();
    assert_eq!(pool.try_acquire(), Some(2));
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.acquisition_counts, vec![2, 2, 2]);
    assert_eq!(snapshot.reuse_counts, vec![1, 1, 1]);
}

#[test]
fn only_matching_process_output_releases_a_submitted_slot() {
    let mut pool = GpuNv12PoolLedger::new(1).unwrap();
    let slot = pool.try_acquire().unwrap();
    pool.mark_ready(slot, 1234).unwrap();
    pool.mark_submitted(slot, 1234).unwrap();
    assert!(pool.release_matched_output(slot, 1235).is_err());
    assert_eq!(pool.try_acquire(), None);
    pool.release_matched_output(slot, 1234).unwrap();
    // The matching ProcessOutput is the release point: the slot must be
    // free before a subsequent acquisition is allowed to reuse it.
    assert!(pool.all_slots_free());

    assert_eq!(pool.try_acquire(), Some(slot));
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.acquisition_counts, vec![2]);
    assert_eq!(snapshot.reuse_counts, vec![1]);
    assert_eq!(snapshot.released_count, 1);
    assert!(!pool.all_slots_free());

    // Complete a second ownership cycle so the test also verifies that a
    // reused slot can be submitted and released again without stale state.
    pool.mark_ready(slot, 5678).unwrap();
    pool.mark_submitted(slot, 5678).unwrap();
    pool.release_matched_output(slot, 5678).unwrap();
    assert!(pool.all_slots_free());
    assert_eq!(pool.snapshot().released_count, 2);
}

#[test]
fn a_rejected_frame_returns_its_slot() {
    let mut pool = GpuNv12PoolLedger::new(1).unwrap();
    let slot = pool.try_acquire().unwrap();
    pool.mark_ready(slot, 9_000).unwrap();
    pool.cancel_ready_submission(slot, 9_000).unwrap();

    let snapshot = pool.snapshot();
    assert_eq!(snapshot.free_slots, 1);
    assert_eq!(snapshot.busy_slots, 0);
    assert_eq!(snapshot.released_count, 0);
}

/// Queues a frame the way capture does; returns whether it was kept and the
/// slot it uses.
fn offer(pool: &mut GpuNv12PoolLedger, timestamp: i64) -> Option<usize> {
    let slot = pool.try_acquire().or_else(|| {
        pool.try_replace_waiting(timestamp)
            .map(|replacement| replacement.slot)
    })?;
    pool.mark_ready(slot, timestamp).unwrap();
    Some(slot)
}

#[test]
fn a_full_pool_replaces_the_least_visible_frame() {
    let mut pool = GpuNv12PoolLedger::new(4).unwrap();
    let first = offer(&mut pool, 0).unwrap();
    assert!(pool.claim_for_encoder(first, 0).unwrap());
    offer(&mut pool, 200).unwrap();
    let closest = offer(&mut pool, 250).unwrap();
    offer(&mut pool, 400).unwrap();

    // 250 sits between 200 and 400; removing it leaves 200, less than the
    // 250 left by 200 (0..250) or by 400 (250..600).
    let replacement = pool.try_replace_waiting(600).unwrap();
    assert_eq!(replacement.slot, closest);
    assert_eq!(replacement.remaining_gap_100ns, 200);
    assert_eq!(pool.snapshot().busy_slots, 4);
    pool.mark_ready(closest, 600).unwrap();

    // The worker skips the old frame once and encodes the new one, which
    // uses the same slot.
    assert!(!pool.claim_for_encoder(closest, 250).unwrap());
    assert!(pool.claim_for_encoder(closest, 250).is_err());
    assert!(pool.claim_for_encoder(closest, 600).unwrap());
    pool.release_matched_output(closest, 600).unwrap();
    assert_eq!(pool.snapshot().free_slots, 1);
}

#[test]
fn frames_in_the_encoder_and_the_first_frame_are_never_replaced() {
    let mut pool = GpuNv12PoolLedger::new(2).unwrap();
    // Nothing was encoded yet: the first frame anchors the timeline.
    offer(&mut pool, 0).unwrap();
    let second = offer(&mut pool, 100).unwrap();
    assert_eq!(pool.try_replace_waiting(1_000).unwrap().slot, second);

    let mut pool = GpuNv12PoolLedger::new(2).unwrap();
    for timestamp in [0, 100] {
        let slot = offer(&mut pool, timestamp).unwrap();
        assert!(pool.claim_for_encoder(slot, timestamp).unwrap());
    }
    assert_eq!(pool.try_replace_waiting(1_000), None);
    assert_eq!(pool.snapshot().busy_slots, 2);
}

/// Feeds an even source while the encoder stops for `stall_ms`, and returns
/// the timestamps that reach it.
fn frames_kept_during_a_stall(replace: bool, frame_ms: i64, stall_ms: i64) -> Vec<i64> {
    let mut pool = GpuNv12PoolLedger::new(12).unwrap();
    let mut commands = std::collections::VecDeque::new();
    let mut encoding = None;
    let mut kept = Vec::new();
    for now in 0..6_000 {
        if encoding.is_some_and(|(_, _, finish)| now >= finish) {
            let (slot, timestamp, _) = encoding.take().unwrap();
            pool.release_matched_output(slot, timestamp).unwrap();
            kept.push(timestamp);
        }
        if now % frame_ms == 0 && now < 4_000 {
            let slot = if replace {
                offer(&mut pool, now)
            } else {
                let slot = pool.try_acquire();
                if let Some(slot) = slot {
                    pool.mark_ready(slot, now).unwrap();
                }
                slot
            };
            if let Some(slot) = slot {
                commands.push_back((slot, now));
            }
        }
        while encoding.is_none() {
            let Some((slot, timestamp)) = commands.pop_front() else {
                break;
            };
            if pool.claim_for_encoder(slot, timestamp).unwrap() {
                let work = if now == 1_000 { stall_ms } else { 7 };
                encoding = Some((slot, timestamp, now + work));
            }
        }
    }
    assert!(pool.all_slots_free());
    assert!(pool.replaced.is_empty());
    assert!(kept.windows(2).all(|pair| pair[0] < pair[1]));
    kept
}

#[test]
fn an_encoder_stall_leaves_small_gaps_instead_of_one_long_pause() {
    let longest = |frames: &[i64]| {
        frames
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .max()
            .unwrap()
    };
    // Short stalls fit in the pool: nothing is lost.
    assert_eq!(frames_kept_during_a_stall(true, 20, 200).len(), 200);

    for (stall_ms, longest_allowed) in [(300, 40), (430, 60), (700, 100)] {
        let before = frames_kept_during_a_stall(false, 20, stall_ms);
        let after = frames_kept_during_a_stall(true, 20, stall_ms);
        // The encoder does the same work, so it keeps as many frames.
        assert_eq!(after.len(), before.len());
        assert!(
            longest(&after) <= longest_allowed && longest(&after) < longest(&before),
            "{stall_ms} ms: {} -> {}",
            longest(&before),
            longest(&after)
        );
    }
}

#[test]
fn invalid_slot_changes_are_rejected() {
    let mut pool = GpuNv12PoolLedger::new(2).unwrap();
    assert!(pool.mark_submitted(0, 42).is_err());
    let slot = pool.try_acquire().unwrap();
    assert!(pool.release_matched_output(slot, 42).is_err());
    pool.quarantine(slot).unwrap();
    assert_eq!(pool.snapshot().quarantined_slots, 1);
    assert_eq!(pool.try_acquire(), Some(1));
    assert!(!pool.all_slots_free());
}

#[test]
fn a_full_pool_waits_for_the_matching_output() {
    let mut pool = GpuNv12PoolLedger::new(3).unwrap();
    let slots = [
        pool.try_acquire().unwrap(),
        pool.try_acquire().unwrap(),
        pool.try_acquire().unwrap(),
    ];
    for (slot, pts) in slots.into_iter().zip([100, 200, 300]) {
        pool.mark_ready(slot, pts).unwrap();
        pool.mark_submitted(slot, pts).unwrap();
    }

    assert_eq!(pool.try_acquire(), None);
    assert!(pool.release_matched_output(slots[1], 201).is_err());
    assert_eq!(pool.try_acquire(), None);

    pool.release_matched_output(slots[1], 200).unwrap();
    assert_eq!(pool.try_acquire(), Some(slots[1]));
    assert_eq!(pool.snapshot().high_watermark, 3);
}

#[test]
fn a_sample_the_encoder_still_holds_keeps_its_slot() {
    let mut pool = GpuNv12PoolLedger::new(2).unwrap();
    for timestamp in [10, 20] {
        let slot = pool.try_acquire().unwrap();
        pool.mark_ready(slot, timestamp).unwrap();
        // The sample cannot be released before its output.
        assert!(pool.hold_matched_output(slot, timestamp).is_err());
        pool.mark_submitted(slot, timestamp).unwrap();
    }
    assert!(!pool.held_samples_starve_capture());
    pool.release_held_sample(0, 10);
    assert_eq!(pool.try_acquire(), None);

    pool.hold_matched_output(0, 10).unwrap();
    assert!(pool.held_samples_starve_capture());
    assert_eq!(pool.try_acquire(), None);
    assert_eq!(pool.try_replace_waiting(1_000), None);
    // A late notice about an older use of the slot changes nothing.
    pool.release_held_sample(0, 9);
    assert_eq!(pool.try_acquire(), None);
    pool.release_held_sample(0, 10);
    assert_eq!(pool.try_acquire(), Some(0));

    pool.hold_matched_output(1, 20).unwrap();
    pool.quarantine_busy_slots();
    pool.release_held_sample(1, 20);
    assert!(pool.slot_is_quarantined(1));
}

#[test]
fn failure_quarantines_every_busy_slot_and_prevents_reuse() {
    let mut pool = GpuNv12PoolLedger::new(3).unwrap();
    let submitted = pool.try_acquire().unwrap();
    pool.mark_ready(submitted, 1_000).unwrap();
    pool.mark_submitted(submitted, 1_000).unwrap();
    let ready = pool.try_acquire().unwrap();
    pool.mark_ready(ready, 2_000).unwrap();
    let converting = pool.try_acquire().unwrap();

    assert_eq!(pool.quarantine_busy_slots(), 3);
    assert_eq!(pool.quarantine_busy_slots(), 0);
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.free_slots, 0);
    assert_eq!(snapshot.busy_slots, 0);
    assert_eq!(snapshot.quarantined_slots, 3);
    assert!(pool.slot_is_quarantined(submitted));
    assert_eq!(pool.try_acquire(), None);
    assert!(pool.release_matched_output(submitted, 1_000).is_err());
    assert!(pool.mark_ready(converting, 3_000).is_err());
}

#[test]
fn quarantine_keeps_the_free_slots() {
    let mut pool = GpuNv12PoolLedger::new(3).unwrap();
    let first = pool.try_acquire().unwrap();
    pool.mark_ready(first, 10).unwrap();
    pool.mark_submitted(first, 10).unwrap();
    let second = pool.try_acquire().unwrap();
    pool.mark_ready(second, 20).unwrap();
    pool.mark_submitted(second, 20).unwrap();
    let third = pool.try_acquire().unwrap();

    pool.release_matched_output(first, 10).unwrap();
    assert_eq!(pool.quarantine_busy_slots(), 2);
    let snapshot = pool.snapshot();
    assert_eq!(snapshot.free_slots, 1);
    assert_eq!(snapshot.quarantined_slots, 2);
    assert_eq!(snapshot.busy_slots, 0);
    assert_eq!(pool.try_acquire(), Some(first));
    pool.quarantine(first).unwrap();
    assert_eq!(pool.try_acquire(), None);
    assert!(pool.mark_ready(third, 30).is_err());
}

/// Reference BT.709 conversion with studio range, as (Y, Cb, Cr).
fn bt709(red: u8, green: u8, blue: u8) -> [f64; 3] {
    let [r, g, b] = [red, green, blue].map(|value| f64::from(value) / 255.0);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        16.0 + 219.0 * luma,
        128.0 + 224.0 * (b - luma) / 1.8556,
        128.0 + 224.0 * (r - luma) / 1.5748,
    ]
}

/// Run on a PC with a GPU:
/// `cargo test -p clipzy gpu_conversion_uses -- --ignored --nocapture`
#[test]
#[ignore = "needs a D3D11 video processor"]
fn gpu_conversion_uses_bt709_studio_range() {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;

    const SIZE: u32 = 128;
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .unwrap();
    let (device, context) = (device.unwrap(), context.unwrap());
    let converter = GpuNv12Converter::new(&device, &context, SIZE, SIZE, 60).unwrap();

    let mut worst = 0.0_f64;
    for color in [
        [255, 255, 255],
        [0, 0, 0],
        [128, 128, 128],
        [220, 40, 40],
        [40, 180, 60],
        [40, 60, 220],
        [224, 172, 140],
    ] {
        let [red, green, blue] = color;
        let pixels = [blue, green, red, 255].repeat((SIZE * SIZE) as usize);
        let mut desc = converter.output_desc();
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: SIZE * 4,
            SysMemSlicePitch: 0,
        };
        let mut source = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
        converter.convert(&source.unwrap()).unwrap();

        let mut desc = converter.output_desc();
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }.unwrap();
        let staging = staging.unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let actual = unsafe {
            context.CopyResource(&staging, converter.output_texture());
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let (bytes, pitch) = (mapped.pData.cast::<u8>(), mapped.RowPitch as usize);
            let half = SIZE as usize / 2;
            let chroma = pitch * (SIZE as usize + half / 2) + half;
            let actual = [
                *bytes.add(pitch * half + half),
                *bytes.add(chroma),
                *bytes.add(chroma + 1),
            ];
            context.Unmap(&staging, 0);
            actual
        };
        let expected = bt709(red, green, blue);
        println!("RGB {color:?}: NV12 {actual:?}, BT.709 {expected:.0?}");
        for (actual, expected) in actual.iter().zip(expected) {
            worst = worst.max((f64::from(*actual) - expected).abs());
        }
    }
    assert!(worst <= 2.0, "largest difference was {worst:.1}");
}

/// One GPU pass that scales and converts must look like scaling first and
/// converting afterwards, also after the source changes its size:
/// `cargo test -p clipzy one_pass -- --ignored --nocapture`
#[test]
#[ignore = "needs a D3D11 video processor"]
fn one_pass_scaling_matches_scaling_before_converting() {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::*;

    const OUTPUT: (u32, u32) = (1_280, 720);
    let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
    let separate = GpuNv12Converter::new(&device, &context, OUTPUT.0, OUTPUT.1, 60).unwrap();
    let mut one_pass = GpuNv12Converter::new(&device, &context, OUTPUT.0, OUTPUT.1, 60).unwrap();
    let bind = D3D11_BIND_VIDEO_ENCODER.0 as u32;
    let mut surfaces = [
        one_pass.create_surface(bind).unwrap(),
        one_pass.create_surface(bind).unwrap(),
    ];
    let read = |texture: &ID3D11Texture2D| {
        let mut desc = separate.output_desc();
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            context.CopyResource(&staging, texture);
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let (width, rows) = (OUTPUT.0 as usize, OUTPUT.1 as usize * 3 / 2);
            let mut pixels = Vec::with_capacity(width * rows);
            for row in 0..rows {
                let start = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start, width));
            }
            context.Unmap(&staging, 0);
            pixels
        }
    };
    for input in [(1_128_u32, 634_u32), (1_920, 1_080), (2_560, 1_440), OUTPUT] {
        let pixels: Vec<u8> = (0..input.1)
            .flat_map(|y| (0..input.0).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let (u, v) = (x * 255 / input.0, y * 255 / input.1);
                let block = if (u / 16 + v / 16) % 2 == 0 { 200 } else { 40 };
                [u as u8, v as u8, block, 255]
            })
            .collect();
        let mut desc = separate.output_desc();
        (desc.Width, desc.Height) = input;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: input.0 * 4,
            SysMemSlicePitch: 0,
        };
        let mut source = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
        let source = source.unwrap();

        let scaler =
            GpuScaler::new(&device, &context, input.0, input.1, OUTPUT.0, OUTPUT.1).unwrap();
        scaler.scale(&source).unwrap();
        separate.convert(scaler.output_texture()).unwrap();
        let expected = read(separate.output_texture());

        if !one_pass.accepts_input(input.0, input.1) {
            one_pass = one_pass.resized_input(input, &mut surfaces).unwrap();
        }
        one_pass.convert_into(&source, &surfaces[0]).unwrap();
        one_pass.copy_surface(&surfaces[0], &surfaces[1]);
        let actual = read(surfaces[1].texture());
        let difference = expected
            .iter()
            .zip(&actual)
            .map(|(a, b)| f64::from(a.abs_diff(*b)))
            .sum::<f64>()
            / expected.len() as f64;
        println!("{input:?}: average difference {difference:.3} of 255");
        assert!(difference < 1.0);
    }
}

/// The shader must give the same picture as the video processor, in every
/// size the screen can have, and both report their time:
/// `cargo test -p clipzy shader_matches -- --ignored --nocapture`
#[test]
#[ignore = "needs a graphics card that can draw on NV12"]
fn shader_matches_the_video_processor() {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::*;

    let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
    for (input, output) in [
        ((1_128_u32, 634_u32), (1_280_u32, 720_u32)),
        ((1_280, 720), (1_280, 720)),
        ((1_920, 1_080), (1_920, 1_080)),
        ((1_920, 1_080), (1_280, 720)),
        ((2_560, 1_440), (1_920, 1_080)),
        ((3_840, 2_160), (1_920, 1_080)),
    ] {
        // Smooth colors, sharp edges and fine lines, as in a game.
        let pixels: Vec<u8> = (0..input.1)
            .flat_map(|y| (0..input.0).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let (u, v) = (x * 255 / input.0, y * 255 / input.1);
                if (x / 40 + y / 40) % 5 == 0 {
                    let line = if (x + y) % 6 < 2 { 230 } else { 30 };
                    [line, line, line, 255]
                } else {
                    let block = if (u / 16 + v / 16) % 2 == 0 { 200 } else { 40 };
                    [u as u8, v as u8, block, 255]
                }
            })
            .collect();
        let shader =
            GpuNv12Converter::with_input_size(&device, &context, input, output.0, output.1, 60)
                .unwrap();
        let mut processor =
            GpuNv12Converter::with_input_size(&device, &context, input, output.0, output.1, 60)
                .unwrap();
        processor.shader = None;
        assert_eq!(shader.method(), "shader");
        assert_eq!(processor.method(), "video processor");

        let mut desc = shader.output_desc();
        (desc.Width, desc.Height) = input;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: input.0 * 4,
            SysMemSlicePitch: 0,
        };
        let mut source = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut source)) }.unwrap();
        let source = source.unwrap();

        let mut pictures = Vec::new();
        let mut times = Vec::new();
        for converter in [&shader, &processor] {
            let surface = converter
                .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                .unwrap();
            for _ in 0..150 {
                converter.convert_into(&source, &surface).unwrap();
                converter.flush();
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            times.push(converter.take_gpu_time());

            let mut desc = converter.output_desc();
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let (width, rows) = (output.0 as usize, output.1 as usize * 3 / 2);
            let mut picture = Vec::with_capacity(width * rows);
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .unwrap();
                let staging = staging.unwrap();
                context.CopyResource(&staging, surface.texture());
                context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                for row in 0..rows {
                    let start = mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize);
                    picture.extend_from_slice(std::slice::from_raw_parts(start, width));
                }
                context.Unmap(&staging, 0);
            }
            pictures.push(picture);
        }
        let luma = (output.0 * output.1) as usize;
        let difference = |range: std::ops::Range<usize>| {
            let count = range.len() as f64;
            pictures[0][range.clone()]
                .iter()
                .zip(&pictures[1][range])
                .map(|(a, b)| f64::from(a.abs_diff(*b)))
                .sum::<f64>()
                / count
        };
        // Average step between neighbours: lower means a softer picture.
        let sharpness = |picture: &[u8]| {
            picture[..luma]
                .windows(2)
                .map(|pair| f64::from(pair[0].abs_diff(pair[1])))
                .sum::<f64>()
                / luma as f64
        };
        let (brightness, color) = (difference(0..luma), difference(luma..luma * 3 / 2));
        println!(
            "{input:?} -> {output:?}: brightness differs {brightness:.2}, color {color:.2}; \
                 sharpness {:.2} / {:.2}; GPU {:.3} / {:.3} ms ({} samples)",
            sharpness(&pictures[0]),
            sharpness(&pictures[1]),
            times[0].average_ms,
            times[1].average_ms,
            times[0].samples,
        );
        assert!(times[0].samples > 0);
        assert!(brightness < 1.0 && color < 1.5);
    }
}

#[test]
fn pool_rejects_zero_capacity() {
    assert!(GpuNv12PoolLedger::new(0).is_err());
}
