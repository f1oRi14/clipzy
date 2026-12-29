//! Saves a real clip while Windows answers "the disk is full" for one folder.
//!
//! Only this test process is affected: its own import tables send file writes
//! through the functions below. No drive is ever filled.

use parking_lot::Mutex;
use std::{
    ffi::{CStr, c_void},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use clipzy_core::AppConfig;
use windows::{
    Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_CURRENT, FILE_NAME_NORMALIZED, GetFileSizeEx, GetFinalPathNameByHandleW,
            SetFilePointerEx,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect},
        },
    },
    core::{PCWSTR, w},
};

use crate::{
    capture::{CaptureOptions, WindowsCaptureEngine},
    clip_folder::{FolderProblem, SavedIn},
    replay_save::SaveJob,
};

const STATUS_DISK_FULL: i32 = 0xC000_007F_u32 as i32;
const FILE_ALLOCATION_INFORMATION: i32 = 19;
const FILE_END_OF_FILE_INFORMATION: i32 = 20;

type WriteFn = unsafe extern "system" fn(
    HANDLE,
    HANDLE,
    *const c_void,
    *const c_void,
    *mut c_void,
    *const c_void,
    u32,
    *const i64,
    *const u32,
) -> i32;
type SetInformationFn =
    unsafe extern "system" fn(HANDLE, *mut c_void, *const c_void, u32, i32) -> i32;

static REAL_WRITE: AtomicUsize = AtomicUsize::new(0);
static REAL_SET_INFORMATION: AtomicUsize = AtomicUsize::new(0);
static REFUSED: AtomicUsize = AtomicUsize::new(0);
/// Folder name with a full disk and the largest file that still fits in it.
static LIMIT: Mutex<Option<(String, i64)>> = Mutex::new(None);

fn exceeds_limit(file: HANDLE, end: impl FnOnce() -> i64) -> bool {
    let limit = LIMIT.lock().clone();
    let Some((folder, limit)) = limit else {
        return false;
    };
    let mut path = [0_u16; 1024];
    let length = unsafe { GetFinalPathNameByHandleW(file, &mut path, FILE_NAME_NORMALIZED) };
    let path = String::from_utf16_lossy(&path[..(length as usize).min(path.len())]);
    let refused = path.contains(&folder) && end() > limit;
    if refused {
        REFUSED.fetch_add(1, Ordering::Relaxed);
    }
    refused
}

unsafe extern "system" fn write_file(
    file: HANDLE,
    event: HANDLE,
    apc: *const c_void,
    apc_context: *const c_void,
    status: *mut c_void,
    buffer: *const c_void,
    length: u32,
    offset: *const i64,
    key: *const u32,
) -> i32 {
    let end = || {
        let mut start = 0;
        let mut size = 0;
        unsafe {
            let _ = SetFilePointerEx(file, 0, Some(&mut start), FILE_CURRENT);
            let _ = GetFileSizeEx(file, &mut size);
            if !offset.is_null() && *offset >= 0 {
                start = *offset;
            }
        }
        size.max(start + i64::from(length))
    };
    if exceeds_limit(file, end) {
        return STATUS_DISK_FULL;
    }
    let real: WriteFn = unsafe { std::mem::transmute(REAL_WRITE.load(Ordering::Relaxed)) };
    unsafe {
        real(
            file,
            event,
            apc,
            apc_context,
            status,
            buffer,
            length,
            offset,
            key,
        )
    }
}

unsafe extern "system" fn set_information(
    file: HANDLE,
    status: *mut c_void,
    information: *const c_void,
    length: u32,
    class: i32,
) -> i32 {
    if matches!(
        class,
        FILE_ALLOCATION_INFORMATION | FILE_END_OF_FILE_INFORMATION
    ) && exceeds_limit(file, || unsafe {
        information.cast::<i64>().read_unaligned()
    }) {
        return STATUS_DISK_FULL;
    }
    let real: SetInformationFn =
        unsafe { std::mem::transmute(REAL_SET_INFORMATION.load(Ordering::Relaxed)) };
    unsafe { real(file, status, information, length, class) }
}

/// Replaces an `ntdll` import of a module loaded in this process.
unsafe fn redirect_import(module: PCWSTR, name: &CStr, replacement: usize, real: &AtomicUsize) {
    unsafe {
        let base = GetModuleHandleW(module).unwrap().0 as *const u8;
        let u32_at = |offset: usize| base.add(offset).cast::<u32>().read_unaligned() as usize;
        let headers = u32_at(0x3C);
        // Second data directory of a 64-bit image: the import table.
        let mut descriptor = u32_at(headers + 24 + 112 + 8);
        while u32_at(descriptor + 12) != 0 {
            let library = CStr::from_ptr(base.add(u32_at(descriptor + 12)).cast());
            if library.to_bytes().eq_ignore_ascii_case(b"ntdll.dll") {
                let (names, addresses) = (u32_at(descriptor), u32_at(descriptor + 16));
                for index in 0.. {
                    let entry = base.add(names + index * 8).cast::<u64>().read_unaligned();
                    if entry == 0 {
                        break;
                    }
                    let by_ordinal = entry >> 63 != 0;
                    if by_ordinal || CStr::from_ptr(base.add(entry as usize + 2).cast()) != name {
                        continue;
                    }
                    let slot = base.add(addresses + index * 8).cast::<usize>().cast_mut();
                    let mut protection = PAGE_PROTECTION_FLAGS::default();
                    VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut protection).unwrap();
                    real.store(slot.read(), Ordering::Relaxed);
                    slot.write(replacement);
                    VirtualProtect(slot.cast(), 8, protection, &mut protection).unwrap();
                    return;
                }
            }
            descriptor += 20;
        }
        panic!("{name:?} is not imported");
    }
}

fn files_in(folder: &Path) -> usize {
    std::fs::read_dir(folder).map_or(0, |entries| entries.count())
}

/// `cargo test -p clipzy full_disk -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "needs an active monitor, audio devices and an H.264 encoder"]
fn a_full_disk_never_costs_the_clip_or_its_audio() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(std::io::stdout)
        .try_init();
    // SAFETY: balanced only by the end of the process.
    let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }.unwrap();
    let engine = WindowsCaptureEngine::start(
        |_| {},
        CaptureOptions::from_config(&AppConfig::default()),
        &crate::audio_devices::ChosenDevices::default(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_secs(9));
    let (video, audio) = {
        let buffer = engine.shared_buffer();
        let buffer = buffer.lock();
        let end_ms = buffer.latest_end_ms().unwrap();
        let video = buffer.snapshot(end_ms, 6_000).unwrap();
        let origin = buffer.timeline_origin_100ns().unwrap();
        let at = |ms: u64| origin + ms as i64 * 10_000;
        let (system, microphone) = engine.shared_audio_buffers();
        let system = system.lock();
        let audio = system
            .snapshot_range(at(video.requested_start_ms), at(video.requested_end_ms))
            .or_else(|_| {
                microphone
                    .lock()
                    .snapshot_range(at(video.requested_start_ms), at(video.requested_end_ms))
            })
            .unwrap();
        (video, audio)
    };
    drop(engine);

    let root = tempfile::tempdir().unwrap();
    let desktop = root.path().join("desktop");
    let save = |output_path: PathBuf, desktop: &Path| {
        SaveJob {
            snapshot: video.clone(),
            system_audio: Some(audio.clone()),
            microphone_audio: None,
            system_audio_volume_percent: 100,
            microphone_volume_percent: 100,
            output_path,
        }
        .save(Some(desktop))
    };
    let (normal, _) = save(root.path().join("normal").join("clip.mp4"), &desktop).unwrap();
    println!("NORMAL {normal:?}");

    // SAFETY: the replacements have the signatures of the functions they stand
    // in for, and nothing else in this process is writing files now.
    unsafe {
        for module in [w!("kernelbase.dll"), PCWSTR::null()] {
            redirect_import(
                module,
                c"NtWriteFile",
                write_file as *const () as usize,
                &REAL_WRITE,
            );
        }
        redirect_import(
            w!("kernelbase.dll"),
            c"NtSetInformationFile",
            set_information as *const () as usize,
            &REAL_SET_INFORMATION,
        );
    }

    let size = normal.bytes_written as i64;
    for (case, limit) in [
        // With no room for even the first bytes, Media Foundation never finishes the
        // file. Free space is checked right before writing, which leaves that out.
        ("header", 1_000),
        ("start", 100_000),
        ("middle", size / 2),
        ("no-room-for-audio", size - 60_000),
        ("end", size - 5_000),
    ] {
        let folder = format!("full-{case}");
        let chosen = root.path().join(&folder);
        *LIMIT.lock() = Some((folder, limit));
        REFUSED.store(0, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let result = save(chosen.join(format!("{case}.mp4")), &desktop);
        println!(
            "CASE {case} limit={limit} refused={} in {:?} left={} -> {result:?}",
            REFUSED.load(Ordering::Relaxed),
            started.elapsed(),
            files_in(&chosen),
        );
        let (report, saved_in) = result.unwrap();
        assert!(REFUSED.load(Ordering::Relaxed) > 0);
        assert_eq!(saved_in, SavedIn::Desktop);
        assert!(report.audio_samples > 0, "the clip lost its audio");
        assert_eq!(files_in(&chosen), 0, "leftovers on the full disk");
    }

    // Both folders on the same full disk.
    *LIMIT.lock() = Some(("both".to_owned(), size / 2));
    let both = root.path().join("both");
    let failure = save(both.join("clips").join("clip.mp4"), &both.join("desktop")).unwrap_err();
    println!("BOTH -> {failure:?}");
    assert_eq!(
        files_in(&both.join("clips")) + files_in(&both.join("desktop")),
        0
    );
    assert_eq!(failure.problem, Some(FolderProblem::DiskFull));
}
