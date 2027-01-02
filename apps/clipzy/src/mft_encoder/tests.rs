use std::time::Duration;

use super::{
    gop::GopAccumulator,
    media_types::no_b_frames_are_guaranteed,
    samples::{
        MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG, MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG,
        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG,
        bgra_to_nv12, bgra_to_nv12_into, contains_idr_nal, copy_bgra_rows_to_rgb32,
        mft_allows_reusable_input_sample,
    },
    worker::{GpuPoolFailureQuarantineGuard, reconcile_hardware_output_timestamp},
    *,
};
use crate::encoded_segment::{H264Format, H264Sample};
use clipzy_core::{BufferLimits, CircularBuffer};
use windows::Win32::{
    Graphics::Direct3D11::D3D11_BIND_VIDEO_ENCODER,
    Media::MediaFoundation::{
        MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
        MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video, MFNominalRange_16_235,
        MFVideoFormat_NV12, MFVideoTransferMatrix_BT709,
    },
};
use windows_core::Interface;

/// A flat picture whose brightness changes with every frame.
fn flat_nv12_frame(width: u32, height: u32, frame_index: u32) -> Vec<u8> {
    let luma_size = width as usize * height as usize;
    let mut bytes = vec![16 + (frame_index * 3 % 220) as u8; luma_size * 3 / 2];
    bytes[luma_size..].fill(if frame_index.is_multiple_of(2) {
        96
    } else {
        160
    });
    bytes
}
#[test]
fn gpu_pool_failure_guard_quarantines_busy_slots_on_drop() {
    let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(2).unwrap()));
    {
        let mut pool = ledger.lock();
        let slot = pool.try_acquire().unwrap();
        pool.mark_ready(slot, 42).unwrap();
        pool.mark_submitted(slot, 42).unwrap();
    }

    {
        let _guard = GpuPoolFailureQuarantineGuard::new(ledger.clone());
    }

    let snapshot = ledger.lock().snapshot();
    assert_eq!(snapshot.busy_slots, 0);
    assert_eq!(snapshot.free_slots, 1);
    assert_eq!(snapshot.quarantined_slots, 1);
    assert_eq!(snapshot.released_count, 0);
}

#[test]
fn samples_are_reused_only_if_the_encoder_allows_it() {
    let no_addref = MFT_INPUT_STREAM_DOES_NOT_ADDREF_FLAG;
    let provides_output_samples = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG;
    let can_provide_output_samples = MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG;

    assert!(mft_allows_reusable_input_sample(
        no_addref,
        provides_output_samples
    ));
    assert!(mft_allows_reusable_input_sample(
        no_addref,
        can_provide_output_samples
    ));
    assert!(!mft_allows_reusable_input_sample(
        0,
        provides_output_samples
    ));
    assert!(!mft_allows_reusable_input_sample(
        no_addref | MFT_INPUT_STREAM_HOLDS_BUFFERS_FLAG,
        provides_output_samples,
    ));
    assert!(!mft_allows_reusable_input_sample(no_addref, 0));
}

#[test]
fn encoder_telemetry_snapshot_reports_queue_and_output_counters() {
    let telemetry = EncoderTelemetry::default();
    telemetry.accepted_frames.store(4, Ordering::Relaxed);
    telemetry.queue_full_drops.store(2, Ordering::Relaxed);
    telemetry.queue_depth.store(3, Ordering::Relaxed);
    telemetry.queue_depth_max.store(5, Ordering::Relaxed);
    telemetry.worker_frames_started.store(3, Ordering::Relaxed);
    telemetry.output_process_calls.store(5, Ordering::Relaxed);
    telemetry.output_samples.store(4, Ordering::Relaxed);
    telemetry.output_bytes.store(12_345, Ordering::Relaxed);

    let snapshot = telemetry.snapshot();
    assert_eq!(snapshot.accepted_frames, 4);
    assert_eq!(snapshot.queue_full_drops, 2);
    assert_eq!(snapshot.queue_depth, 3);
    assert_eq!(snapshot.queue_depth_maximum, 5);
    assert_eq!(snapshot.worker_frames_started, 3);
    assert_eq!(snapshot.output_process_calls, 5);
    assert_eq!(snapshot.output_samples, 4);
    assert_eq!(snapshot.output_bytes, 12_345);
}

#[test]
fn baseline_never_has_b_frames() {
    assert!(no_b_frames_are_guaranteed(Some(66), false, false));
    assert!(!no_b_frames_are_guaranteed(None, false, false));
}

#[test]
fn high_and_main_profiles_require_a_zero_b_frame_guarantee() {
    for profile in [Some(100), Some(77), None] {
        assert!(!no_b_frames_are_guaranteed(profile, false, false));
        assert!(no_b_frames_are_guaranteed(profile, false, true));
    }
    assert!(no_b_frames_are_guaranteed(Some(100), true, false));
    assert!(no_b_frames_are_guaranteed(Some(77), true, false));
    assert!(no_b_frames_are_guaranteed(None, true, false));
}

/// Run on a PC with a hardware encoder:
/// `cargo test -p clipzy hardware_encoder_keeps -- --ignored --nocapture`
#[test]
#[ignore = "needs a hardware H.264 encoder"]
fn hardware_encoder_keeps_input_order_and_timestamps() {
    check_encoder_output(EncoderSelection::HardwareOnly);
}

/// Windows N editions may lack this encoder, so it is not a default test.
#[test]
#[ignore = "needs the Windows software H.264 encoder"]
fn software_encoder_keeps_input_order_and_timestamps() {
    check_encoder_output(EncoderSelection::SoftwareOnly);
}

/// Sends frames much faster than the encoder accepts them, so waiting frames
/// are replaced all the time, and checks that every frame of the saved clip
/// shows its own picture:
/// `cargo test -p clipzy replaced_gpu_frames -- --ignored --nocapture`
#[test]
#[ignore = "needs a hardware H.264 encoder that accepts GPU surfaces"]
fn replaced_gpu_frames_never_mix_pictures_or_timestamps() {
    for held in ["0", "4"] {
        // SAFETY: hardware tests run one at a time, and the encoder thread
        // starts afterwards.
        unsafe { std::env::set_var("CLIPZY_TEST_HELD_SAMPLES", held) };
        println!("samples held after their output: {held}");
        check_replaced_gpu_frames();
    }
    unsafe { std::env::remove_var("CLIPZY_TEST_HELD_SAMPLES") };
}

/// An encoder that never returns its surfaces must fail, so that capture
/// changes to the other input path, instead of leaving the clip frozen.
#[test]
#[ignore = "needs a hardware H.264 encoder that accepts GPU surfaces"]
fn an_encoder_that_keeps_every_surface_is_given_up() {
    use crate::gpu_scaler::GpuNv12Converter;

    // SAFETY: as above.
    unsafe { std::env::set_var("CLIPZY_TEST_HELD_SAMPLES", "1000") };
    let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
    let multithread: windows::Win32::Graphics::Direct3D11::ID3D11Multithread =
        context.cast().unwrap();
    let _ = unsafe { multithread.SetMultithreadProtected(true) };
    let converter = GpuNv12Converter::new(&device, &context, 1_280, 720, 60).unwrap();
    let surfaces: Vec<_> = (0..12)
        .map(|_| {
            converter
                .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                .unwrap()
        })
        .collect();
    let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(12).unwrap()));
    let mut encoder = VideoEncoder::start_gpu_surface_hardware_only(
        1_280,
        720,
        60,
        17_777_777,
        2,
        SendDirectX::new(device.clone()),
        Arc::clone(&ledger),
        12,
    )
    .unwrap();
    let started = Instant::now();
    let mut failure = None;
    let mut timestamp = 0;
    while failure.is_none() && started.elapsed() < Duration::from_secs(8) {
        let slot = ledger.lock().try_acquire();
        if let Some(slot) = slot {
            ledger.lock().mark_ready(slot, timestamp).unwrap();
            let _ = encoder.submit_gpu_surface(GpuEncoderSurfaceFrame {
                slot_index: slot,
                source_timestamp_100ns: timestamp,
                encoder_timestamp_100ns: timestamp,
                duration_100ns: 166_667,
                texture: SendDirectX::new(surfaces[slot].texture().clone()),
            });
            timestamp += 166_667;
        }
        while let Some(event) = encoder.try_event() {
            if let EncoderEvent::Error(error) = event {
                failure = Some(error);
            }
        }
        thread::sleep(Duration::from_millis(16));
    }
    unsafe { std::env::remove_var("CLIPZY_TEST_HELD_SAMPLES") };
    println!("{failure:?} after {:?}", started.elapsed());
    assert!(
        failure
            .unwrap()
            .contains("does not return the GPU surfaces")
    );
    assert_eq!(ledger.lock().try_acquire(), None);
}

fn check_replaced_gpu_frames() {
    use crate::gpu_scaler::GpuNv12Converter;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    const FRAMES: i64 = 900;
    const INTERVAL: i64 = 166_667;
    const POOL: usize = 12;
    const SHADES: i64 = 20;
    let (width, height) = (1_920_u32, 1_080_u32);
    let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
    let multithread: ID3D11Multithread = context.cast().unwrap();
    let _ = unsafe { multithread.SetMultithreadProtected(true) };
    let converter = GpuNv12Converter::new(&device, &context, width, height, 60).unwrap();
    let surfaces: Vec<_> = (0..POOL)
        .map(|_| {
            converter
                .create_surface(D3D11_BIND_VIDEO_ENCODER.0 as u32)
                .unwrap()
        })
        .collect();
    let mut desc = converter.output_desc();
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
    let (mut source, mut target) = (None, None);
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut source))
            .unwrap();
        device
            .CreateRenderTargetView(source.as_ref().unwrap(), None, Some(&mut target))
            .unwrap();
    }
    let (source, target) = (source.unwrap(), target.unwrap());
    let ledger = Arc::new(Mutex::new(GpuNv12PoolLedger::new(POOL).unwrap()));
    let mut encoder = VideoEncoder::start_gpu_surface_hardware_only(
        width,
        height,
        60,
        40_000_000,
        2,
        SendDirectX::new(device.clone()),
        Arc::clone(&ledger),
        POOL,
    )
    .unwrap();

    let mut expected = std::collections::BTreeSet::new();
    let mut waiting = [0_i64; POOL];
    let (mut replaced, mut discarded) = (0, 0);
    for index in 0..FRAMES {
        let timestamp = index * INTERVAL;
        // A pause now and then lets the encoder catch up, as in a game.
        if index % 300 == 299 {
            std::thread::sleep(Duration::from_millis(250));
        }
        let slot = {
            let mut pool = ledger.lock();
            match pool.try_acquire() {
                Some(slot) => slot,
                None => match pool.try_replace_waiting(timestamp) {
                    Some(replacement) => {
                        assert!(expected.remove(&waiting[replacement.slot]));
                        encoder.note_replaced_gpu_surface();
                        replaced += 1;
                        replacement.slot
                    }
                    None => {
                        discarded += 1;
                        std::thread::sleep(Duration::from_micros(300));
                        continue;
                    }
                },
            }
        };
        let shade = (index % SHADES) as f32 / SHADES as f32;
        unsafe { context.ClearRenderTargetView(&target, &[shade, shade, shade, 1.0]) };
        converter.convert_into(&source, &surfaces[slot]).unwrap();
        converter.flush();
        ledger.lock().mark_ready(slot, timestamp).unwrap();
        assert!(
            encoder
                .submit_gpu_surface(GpuEncoderSurfaceFrame {
                    slot_index: slot,
                    source_timestamp_100ns: timestamp,
                    encoder_timestamp_100ns: timestamp,
                    duration_100ns: INTERVAL,
                    texture: SendDirectX::new(surfaces[slot].texture().clone()),
                })
                .unwrap()
        );
        waiting[slot] = timestamp;
        expected.insert(timestamp);
    }

    let mut buffer = CircularBuffer::new(BufferLimits {
        retention_ms: 60_000,
        memory_bytes: 256 * 1024 * 1024,
        disk_bytes: 64 * 1024 * 1024,
    })
    .unwrap();
    let mut timestamps = Vec::new();
    for event in encoder.stop_and_drain().unwrap() {
        match event {
            EncoderEvent::Backend { name, .. } => println!("{name}"),
            EncoderEvent::Gop {
                start_ms,
                duration_ms,
                payload,
            } => {
                let segment = crate::encoded_segment::decode_segment(&payload).unwrap();
                timestamps.extend(segment.samples.iter().map(|sample| sample.pts_100ns));
                buffer
                    .push_segment(start_ms, duration_ms, true, payload.clone())
                    .unwrap();
            }
            EncoderEvent::Error(error) => panic!("{error}"),
            EncoderEvent::Finished => {}
        }
    }
    println!(
        "{FRAMES} frames: {} encoded, {replaced} replaced, {discarded} discarded",
        timestamps.len()
    );
    assert!(replaced > 50, "the test did not saturate the encoder");
    assert_eq!(timestamps, expected.into_iter().collect::<Vec<_>>());
    assert_eq!(encoder.stats().queue_depth, 0);

    // Decode the clip: each picture must be the one its timestamp says.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.mp4");
    let end_ms = buffer.latest_end_ms().unwrap();
    let snapshot = buffer.snapshot_range(0, end_ms).unwrap();
    crate::remux::remux_snapshot(&snapshot, None, None, &path, 100, 100).unwrap();
    let _runtime = MfRuntime::start().unwrap();
    let file = windows::core::HSTRING::from(path.as_os_str());
    const VIDEO: u32 = 0xFFFF_FFFC;
    let mut wrong = 0;
    let mut decoded = 0;
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&file, None).unwrap();
        let media_type = MFCreateMediaType().unwrap();
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .unwrap();
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .unwrap();
        reader
            .SetCurrentMediaType(VIDEO, None, &media_type)
            .unwrap();
        while decoded < timestamps.len() {
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
                .unwrap();
            let Some(sample) = sample else {
                assert_eq!(flags & 2, 0, "clip ended after {decoded} frames");
                continue;
            };
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let (mut data, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut length)).unwrap();
            let luma = f64::from(*data.add(length as usize / 3));
            buffer.Unlock().unwrap();
            let shade = (timestamps[decoded] / INTERVAL % SHADES) as f64 / SHADES as f64;
            if (luma - (16.0 + 219.0 * shade)).abs() > 4.0 {
                wrong += 1;
            }
            decoded += 1;
        }
    }
    assert_eq!(wrong, 0, "of {decoded} pictures");
}
fn check_encoder_output(selection: EncoderSelection) {
    const FRAMES: i64 = 240;
    const INTERVAL: i64 = 166_667;
    let (width, height) = (1_280_u32, 720_u32);
    let mut encoder =
        VideoEncoder::start_with_selection(width, height, 60, 17_777_777, 2, selection).unwrap();
    for index in 0..FRAMES {
        let mut bgra = vec![255_u8; (width * height * 4) as usize];
        for (offset, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (offset as i64 % 1_280, offset as i64 / 1_280);
            pixel[0] = ((x + index * 9) ^ y) as u8;
            pixel[1] = ((x - index * 5) * y / 64) as u8;
            pixel[2] = (y + index * 3) as u8;
        }
        let bgra = std::sync::Arc::new(bgra);
        while !encoder
            .submit(RawFrame {
                timestamp_100ns: index * INTERVAL,
                duration_100ns: INTERVAL,
                width,
                height,
                row_pitch: width * 4,
                bgra: std::sync::Arc::clone(&bgra),
                nv12: None,
            })
            .unwrap()
        {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let mut buffer = CircularBuffer::new(BufferLimits {
        retention_ms: 10_000,
        memory_bytes: 64 * 1024 * 1024,
        disk_bytes: 64 * 1024 * 1024,
    })
    .unwrap();
    let mut timestamps = Vec::new();
    for event in encoder.stop_and_drain().unwrap() {
        match event {
            EncoderEvent::Backend { name, .. } => println!("{name}"),
            EncoderEvent::Gop {
                start_ms,
                duration_ms,
                payload,
            } => {
                let segment = crate::encoded_segment::decode_segment(&payload).unwrap();
                // The Windows software encoder ignores the description, so
                // the MP4 check below covers both encoders.
                let color = crate::h264_sps::sps_color_description(&segment.format.sequence_header);
                println!("stream color description: {color:?}");
                assert!(matches!(color, None | Some((false, [1, 1, 1]))));
                buffer
                    .push_segment(start_ms, duration_ms, true, payload.clone())
                    .unwrap();
                println!(
                    "profile {} with {} samples",
                    segment.format.profile,
                    segment.samples.len()
                );
                timestamps.extend(segment.samples.iter().map(|sample| sample.pts_100ns));
            }
            EncoderEvent::Error(error) => panic!("{error}"),
            EncoderEvent::Finished => {}
        }
    }
    let expected: Vec<i64> = (0..FRAMES).map(|index| index * INTERVAL).collect();
    assert_eq!(timestamps, expected);

    // Save a real clip and let Windows read back its color description.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip.mp4");
    let snapshot = buffer.snapshot_range(500, 3_500).unwrap();
    let report = crate::remux::remux_snapshot(&snapshot, None, None, &path, 100, 100).unwrap();
    assert_eq!(report.duration_ms, 3_000);
    // A press right after startup saves a short clip from the first frame.
    assert_eq!(buffer.continuous_start_ms(), Some(0));
    let short_path = directory.path().join("short.mp4");
    let short = buffer.snapshot_range(0, 1_200).unwrap();
    let report = crate::remux::remux_snapshot(&short, None, None, &short_path, 100, 100).unwrap();
    assert_eq!(report.duration_ms, 1_200);
    let _runtime = MfRuntime::start().unwrap();
    let file = windows::core::HSTRING::from(path.as_os_str());
    const VIDEO: u32 = 0xFFFF_FFFC;
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&file, None).unwrap();
        let native = reader.GetNativeMediaType(VIDEO, 0).unwrap();
        assert_eq!(
            native.GetUINT32(&MF_MT_YUV_MATRIX).unwrap(),
            MFVideoTransferMatrix_BT709.0 as u32
        );
        assert_eq!(
            native.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap(),
            MFNominalRange_16_235.0 as u32
        );
        let (mut flags, mut sample) = (0, None);
        reader
            .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
            .unwrap();
        assert!(sample.is_some());
    }
}

#[test]
fn input_queue_capacity_scales_with_frame_memory() {
    assert_eq!(calculate_input_queue_capacity(1920, 1080), 6);
    assert_eq!(calculate_input_queue_capacity(2560, 1440), 3);
    assert_eq!(calculate_input_queue_capacity(3840, 2160), 2);
    assert_eq!(
        calculate_input_queue_capacity(0, 1080),
        INPUT_QUEUE_MIN_CAPACITY
    );
}

#[test]
fn converts_a_solid_bgra_frame_to_nv12() {
    let frame = RawFrame {
        timestamp_100ns: 0,
        duration_100ns: 166_667,
        width: 2,
        height: 2,
        row_pitch: 8,
        bgra: std::sync::Arc::new(vec![
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ]),
        nv12: None,
    };
    let nv12 = bgra_to_nv12(&frame).unwrap();
    assert_eq!(nv12.len(), 6);
    assert!(nv12[0..4].iter().all(|value| *value == nv12[0]));
}

#[test]
fn cpu_conversion_uses_bt709_studio_range() {
    for (red, green, blue, expected) in [
        (255, 255, 255, [235, 128, 128]),
        (0, 0, 0, [16, 128, 128]),
        (128, 128, 128, [126, 128, 128]),
        (220, 40, 40, [83, 110, 207]),
        (40, 180, 60, [138, 89, 71]),
        (40, 60, 220, [74, 200, 113]),
        (224, 172, 140, [171, 109, 152]),
    ] {
        let nv12 = bgra_to_nv12(&RawFrame {
            timestamp_100ns: 0,
            duration_100ns: 166_667,
            width: 2,
            height: 2,
            row_pitch: 8,
            bgra: std::sync::Arc::new([blue, green, red, 255].repeat(4)),
            nv12: None,
        })
        .unwrap();
        for (actual, expected) in [nv12[0], nv12[4], nv12[5]].into_iter().zip(expected) {
            assert!(
                (i32::from(actual) - expected).abs() <= 2,
                "RGB {red},{green},{blue} became {nv12:?}, expected {expected}"
            );
        }
    }
}

#[test]
fn both_nv12_writers_give_the_same_image() {
    let frame = RawFrame {
        timestamp_100ns: 123,
        duration_100ns: 166_667,
        width: 2,
        height: 2,
        row_pitch: 12,
        bgra: std::sync::Arc::new(vec![
            0, 0, 255, 255, 0, 255, 0, 255, 11, 12, 13, 14, 255, 0, 0, 255, 255, 255, 255, 255, 21,
            22, 23, 24,
        ]),
        nv12: None,
    };
    let expected = bgra_to_nv12(&frame).unwrap();
    let mut destination = vec![0_u8; expected.len() + 8];
    bgra_to_nv12_into(&frame, &mut destination).unwrap();
    assert_eq!(&destination[..expected.len()], expected.as_slice());
    assert!(
        destination[expected.len()..]
            .iter()
            .all(|value| *value == 0)
    );
}

#[test]
fn direct_nv12_writer_rejects_short_destination() {
    let frame = RawFrame {
        timestamp_100ns: 0,
        duration_100ns: 166_667,
        width: 2,
        height: 2,
        row_pitch: 8,
        bgra: std::sync::Arc::new(vec![0; 16]),
        nv12: None,
    };
    assert!(bgra_to_nv12_into(&frame, &mut [0_u8; 5]).is_err());
}

#[test]
fn preconverted_nv12_is_copied_without_reading_bgra() {
    let expected = vec![16, 32, 48, 64, 128, 128];
    let mut pooled = PooledNv12Buffer::acquire(expected.len());
    pooled.as_mut_slice().copy_from_slice(&expected);
    let frame = RawFrame {
        timestamp_100ns: 0,
        duration_100ns: 166_667,
        width: 2,
        height: 2,
        row_pitch: 0,
        bgra: std::sync::Arc::new(Vec::new()),
        nv12: Some(std::sync::Arc::new(pooled)),
    };
    let mut destination = [0_u8; 6];
    bgra_to_nv12_into(&frame, &mut destination).unwrap();
    assert_eq!(destination.as_slice(), expected.as_slice());
}

#[test]
fn rgb32_packing_uses_tight_rows_without_changing_pixels() {
    let source = vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
    let mut destination = vec![0; source.len()];
    copy_bgra_rows_to_rgb32(&source, 8, 2, 2, &mut destination).unwrap();
    assert_eq!(destination, source);
}

#[test]
fn rgb32_packing_removes_row_padding_without_changing_pixels() {
    let source = vec![
        1, 2, 3, 255, 4, 5, 6, 255, 90, 91, 92, 93, 7, 8, 9, 255, 10, 11, 12, 255, 94, 95, 96, 97,
    ];
    let mut destination = vec![0; 16];
    copy_bgra_rows_to_rgb32(&source, 12, 2, 2, &mut destination).unwrap();
    assert_eq!(
        destination,
        vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
    );
}

#[test]
fn rgb32_packing_rejects_truncated_or_short_stride_frames() {
    let mut destination = vec![0; 16];
    assert!(copy_bgra_rows_to_rgb32(&[0; 8], 8, 2, 2, &mut destination).is_err());
    assert!(copy_bgra_rows_to_rgb32(&[0; 16], 7, 2, 2, &mut destination).is_err());
}

#[test]
fn hardware_probe_frame_has_valid_nv12_layout() {
    for frame_index in [6, 7] {
        let bytes = flat_nv12_frame(640, 360, frame_index);
        let y_size = 640 * 360;
        let expected_chroma = if frame_index & 1 == 0 { 96 } else { 160 };

        assert_eq!(bytes.len(), y_size * 3 / 2);
        assert!(bytes[..y_size].iter().any(|value| *value != 128));
        assert!(
            bytes[y_size..]
                .iter()
                .all(|value| *value == expected_chroma)
        );
    }
}

#[test]
fn output_takes_the_input_time_without_b_frames() {
    let mut sample = H264Sample {
        pts_100ns: 0,
        duration_100ns: 166_667,
        keyframe: true,
        data: vec![0, 0, 0, 1, 0x65],
    };

    assert!(reconcile_hardware_output_timestamp(
        &mut sample,
        333_334,
        true,
    ));
    assert_eq!(sample.pts_100ns, 333_334);
}

#[test]
fn output_keeps_its_time_with_possible_b_frames() {
    let mut sample = H264Sample {
        pts_100ns: 500_000,
        duration_100ns: 166_667,
        keyframe: true,
        data: vec![0, 0, 0, 1, 0x65],
    };

    assert!(!reconcile_hardware_output_timestamp(
        &mut sample,
        333_334,
        false,
    ));
    assert_eq!(sample.pts_100ns, 500_000);
}

#[test]
fn gop_accumulator_holds_frames_across_dropped_capture_intervals() {
    let format = H264Format {
        width: 2,
        height: 2,
        frame_rate: 60,
        bitrate: 1_000_000,
        profile: 66,
        level: 30,
        sequence_header: vec![0, 0, 0, 1, 0x67],
    };
    let mut gops = GopAccumulator::new(format);
    let sample = |pts_100ns, keyframe| H264Sample {
        pts_100ns,
        duration_100ns: 166_667,
        keyframe,
        data: vec![0, 0, 0, 1, 0x65],
    };

    assert!(gops.push(sample(0, true)).unwrap().is_none());
    assert!(gops.push(sample(166_667, false)).unwrap().is_none());
    assert!(gops.push(sample(800_000, false)).unwrap().is_none());

    // The next IDR arrives at 1 second. The last picture must remain on
    // screen until that point even though several capture frames were lost.
    let completed = gops.push(sample(10_000_000, true)).unwrap().unwrap();
    assert_eq!(completed.0, 0);
    assert_eq!(completed.1, 1_000);

    let segment = crate::encoded_segment::decode_segment(&completed.2).unwrap();
    assert_eq!(segment.samples[0].duration_100ns, 166_667);
    assert_eq!(segment.samples[1].duration_100ns, 633_333);
    assert_eq!(segment.samples[2].duration_100ns, 9_200_000);
}

#[test]
fn gop_accumulator_rejects_non_monotonic_encoder_timestamps() {
    let format = H264Format {
        width: 2,
        height: 2,
        frame_rate: 60,
        bitrate: 1_000_000,
        profile: 66,
        level: 30,
        sequence_header: vec![0, 0, 0, 1, 0x67],
    };
    let mut gops = GopAccumulator::new(format);
    let sample = |pts_100ns| H264Sample {
        pts_100ns,
        duration_100ns: 166_667,
        keyframe: true,
        data: vec![0, 0, 0, 1, 0x65],
    };

    gops.push(sample(1_000_000)).unwrap();
    let error = gops.push(sample(900_000)).unwrap_err();
    assert!(error.contains("non-increasing presentation timestamps"));
}

#[test]
fn a_keyframe_is_recognized_by_its_first_slice() {
    let annex_b = |kinds: &[u8]| -> Vec<u8> {
        kinds
            .iter()
            .flat_map(|kind| [0, 0, 0, 1, 0x60 | kind, 0x88, 0x84])
            .collect()
    };
    // The length of the last one looks like a mark of the other format.
    let length_prefixed = |kinds: &[u8]| -> Vec<u8> {
        kinds
            .iter()
            .flat_map(|kind| {
                let mut unit = vec![0, 0, 1, 0x41, 0x60 | kind];
                unit.resize(4 + 0x141, 0x88);
                unit
            })
            .collect()
    };
    for write in [&annex_b as &dyn Fn(&[u8]) -> Vec<u8>, &length_prefixed] {
        assert!(contains_idr_nal(&write(&[9, 7, 8, 5, 5])));
        assert!(contains_idr_nal(&write(&[5])));
        assert!(!contains_idr_nal(&write(&[9, 1, 1])));
        assert!(!contains_idr_nal(&write(&[9, 7, 8])));
    }
    assert!(!contains_idr_nal(&[]));
}
