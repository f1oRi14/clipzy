//! Periodic record of clipzy's own memory, handles, and processor time, so a
//! long session can be checked for growth from its log. It also records how full
//! the graphics card is, which explains slow stretches of a game.

use std::{
    collections::BTreeMap,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{FILETIME, HANDLE},
        System::{
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Performance::{
                PDH_FMT, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_FMT_LARGE, PDH_HCOUNTER,
                PDH_HQUERY,
            },
            Threading::{GetCurrentProcess, GetProcessHandleCount, GetProcessTimes},
        },
    },
    core::{PCSTR, PCWSTR, s, w},
};

pub const REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// `PROCESS_MEMORY_COUNTERS_EX`.
#[repr(C)]
#[derive(Default)]
struct MemoryCounters {
    size: u32,
    page_fault_count: u32,
    peak_working_set: usize,
    working_set: usize,
    quota: [usize; 4],
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut MemoryCounters, size: u32) -> i32;
}

struct Usage {
    working_set: usize,
    private_bytes: usize,
    handles: u32,
    processor_time: Duration,
}

impl Usage {
    fn now() -> Option<Self> {
        let size = size_of::<MemoryCounters>() as u32;
        let mut memory = MemoryCounters {
            size,
            ..Default::default()
        };
        let mut handles = 0;
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: the pseudo handle is always valid and every output outlives
        // the call that fills it.
        unsafe {
            let process = GetCurrentProcess();
            if K32GetProcessMemoryInfo(process, &mut memory, size) == 0 {
                return None;
            }
            GetProcessHandleCount(process, &mut handles).ok()?;
            GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
        }
        let ticks =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        Some(Self {
            working_set: memory.working_set,
            private_bytes: memory.private_usage,
            handles,
            processor_time: Duration::from_nanos((ticks(kernel) + ticks(user)) * 100),
        })
    }
}

type CollectQueryData = unsafe extern "system" fn(PDH_HQUERY) -> u32;
type GetCounterArray = unsafe extern "system" fn(
    PDH_HCOUNTER,
    PDH_FMT,
    *mut u32,
    *mut u32,
    *mut PDH_FMT_COUNTERVALUE_ITEM_W,
) -> u32;

/// Dedicated memory in use on each graphics card by every program together, and
/// how busy the card is, as Task Manager shows them. `pdh.dll` is loaded at run
/// time: a trimmed Windows without it, or with its counters disabled, only loses
/// these values.
struct GraphicsMemory {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    engines: Option<PDH_HCOUNTER>,
    collect: CollectQueryData,
    values: GetCounterArray,
}

// SAFETY: PDH handles are not tied to a thread, and only one thread at a time
// owns this value.
unsafe impl Send for GraphicsMemory {}

impl GraphicsMemory {
    /// Opening the counters takes about half a second, so it happens on its own
    /// thread; the receiver gets the result, or nothing if they are unavailable.
    fn open_in_background() -> Receiver<Self> {
        let (sender, receiver) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("clipzy-gpu-counters".to_owned())
            .spawn(move || {
                if let Some(memory) = Self::open() {
                    let _ = sender.send(memory);
                }
            });
        receiver
    }

    fn open() -> Option<Self> {
        type OpenQuery = unsafe extern "system" fn(PCWSTR, usize, *mut PDH_HQUERY) -> u32;
        type AddCounter =
            unsafe extern "system" fn(PDH_HQUERY, PCWSTR, usize, *mut PDH_HCOUNTER) -> u32;

        // SAFETY: the signatures match the documented PDH functions, the module
        // stays loaded, and every output outlives the call that fills it.
        unsafe {
            let library = LoadLibraryExW(w!("pdh.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let function = |name: PCSTR| GetProcAddress(library, name);
            let open: OpenQuery = std::mem::transmute(function(s!("PdhOpenQueryW"))?);
            let add: AddCounter = std::mem::transmute(function(s!("PdhAddEnglishCounterW"))?);
            let collect: CollectQueryData =
                std::mem::transmute(function(s!("PdhCollectQueryData"))?);
            let values: GetCounterArray =
                std::mem::transmute(function(s!("PdhGetFormattedCounterArrayW"))?);

            // The query lives as long as clipzy, so it is never closed.
            let mut query = PDH_HQUERY::default();
            if open(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            let mut counter = PDH_HCOUNTER::default();
            let path = w!(r"\GPU Adapter Memory(*)\Dedicated Usage");
            let mut engines = PDH_HCOUNTER::default();
            let engines_path = w!(r"\GPU Engine(*)\Utilization Percentage");
            let engines = (add(query, engines_path, 0, &mut engines) == 0).then_some(engines);
            (add(query, path, 0, &mut counter) == 0).then_some(Self {
                query,
                counter,
                engines,
                collect,
                values,
            })
        }
    }

    /// Reads a counter with one value per instance. `None` if Windows has none.
    fn read<T>(
        &self,
        counter: PDH_HCOUNTER,
        format: PDH_FMT,
        value: impl Fn(&PDH_FMT_COUNTERVALUE_ITEM_W) -> T,
    ) -> Option<Vec<T>> {
        // SAFETY: the first call asks for the size and the second one receives a
        // buffer of at least that size with the alignment of its items. The names
        // the items point to are inside the same buffer.
        unsafe {
            let (mut bytes, mut count) = (0, 0);
            (self.values)(
                counter,
                format,
                &mut bytes,
                &mut count,
                std::ptr::null_mut(),
            );
            let items = (bytes as usize).div_ceil(size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>());
            let mut buffer = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); items];
            let status =
                (self.values)(counter, format, &mut bytes, &mut count, buffer.as_mut_ptr());
            (status == 0).then(|| buffer.iter().take(count as usize).map(value).collect())
        }
    }

    /// Takes the measurement that the other functions return.
    fn collect(&self) -> bool {
        // SAFETY: the query stays open.
        unsafe { (self.collect)(self.query) == 0 }
    }

    /// Cards in use, fullest first, in MiB.
    fn used_mib(&self) -> Option<Vec<i64>> {
        let mut used = self.read(self.counter, PDH_FMT_LARGE, |item| {
            // SAFETY: the format asked for this member.
            unsafe { item.FmtValue.Anonymous.largeValue / (1024 * 1024) }
        })?;
        used.retain(|used| *used > 0);
        used.sort_unstable_by(|first, second| second.cmp(first));
        Some(used)
    }

    /// Average use of the graphics card since the previous `collect`.
    fn engine_use(&self) -> Option<EngineUse> {
        let engines = self.read(self.engines?, PDH_FMT_DOUBLE, |item| {
            // SAFETY: the name is valid while the buffer lives, and the format
            // asked for this member.
            unsafe {
                (
                    item.szName.to_string().unwrap_or_default(),
                    item.FmtValue.Anonymous.doubleValue,
                )
            }
        })?;
        Some(EngineUse::new(&engines, std::process::id()))
    }
}

/// Percentage of each part of the graphics card (3D, Copy, VideoEncode...).
#[derive(Debug, Default, PartialEq)]
struct EngineUse {
    clipzy: BTreeMap<String, f64>,
    all_programs: BTreeMap<String, f64>,
}

impl EngineUse {
    /// The names look like `pid_123_luid_0x0_0x1_phys_0_eng_0_engtype_3D`.
    fn new(engines: &[(String, f64)], process: u32) -> Self {
        let own = format!("pid_{process}_");
        let mut result = Self::default();
        for (name, percent) in engines {
            let Some((_, kind)) = name.split_once("engtype_") else {
                continue;
            };
            if name.starts_with(&own) {
                *result.clipzy.entry(kind.to_owned()).or_default() += percent;
            }
            *result.all_programs.entry(kind.to_owned()).or_default() += percent;
        }
        for values in [&mut result.clipzy, &mut result.all_programs] {
            values.retain(|_, percent| {
                *percent = (*percent * 100.0).round() / 100.0;
                *percent > 0.0
            });
        }
        result
    }
}
pub struct UsageReporter {
    started: Instant,
    previous: Option<(Instant, Duration)>,
    opening_graphics_memory: Receiver<GraphicsMemory>,
    graphics_memory: Option<GraphicsMemory>,
}

impl UsageReporter {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            previous: None,
            opening_graphics_memory: GraphicsMemory::open_in_background(),
            graphics_memory: None,
        }
    }

    pub fn report(&mut self) {
        let Some(usage) = Usage::now() else {
            return;
        };
        let now = Instant::now();
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        // Share of the whole processor, as Task Manager shows it.
        let processor_percent = self.previous.map(|(then, processor_time)| {
            let used = usage.processor_time.saturating_sub(processor_time);
            100.0 * used.as_secs_f64() / (now - then).as_secs_f64() / processors as f64
        });
        self.previous = Some((now, usage.processor_time));
        if self.graphics_memory.is_none() {
            self.graphics_memory = self.opening_graphics_memory.try_recv().ok();
        }
        let graphics = self
            .graphics_memory
            .as_ref()
            .filter(|graphics| graphics.collect());
        // Averages of the last minute.
        let engines = graphics
            .and_then(GraphicsMemory::engine_use)
            .unwrap_or_default();
        tracing::info!(
            uptime_minutes = self.started.elapsed().as_secs() / 60,
            working_set_mib = usage.working_set / (1024 * 1024),
            private_mib = usage.private_bytes / (1024 * 1024),
            handles = usage.handles,
            processor_percent = processor_percent.map(|percent| (percent * 100.0).round() / 100.0),
            graphics_memory_used_mib = ?graphics
                .and_then(GraphicsMemory::used_mib)
                .unwrap_or_default(),
            clipzy_graphics_percent = ?engines.clipzy,
            all_programs_graphics_percent = ?engines.all_programs,
            "clipzy resource usage"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test -p clipzy graphics_memory_is_read -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the Windows graphics counters"]
    fn graphics_memory_is_read_without_delaying_the_interface() {
        let started = Instant::now();
        let opening = GraphicsMemory::open_in_background();
        assert!(started.elapsed() < Duration::from_millis(20));
        let memory = opening.recv_timeout(Duration::from_secs(10)).unwrap();
        println!("opened in {:?}", started.elapsed());
        for _ in 0..3 {
            let started = Instant::now();
            assert!(memory.collect());
            let used = memory.used_mib().unwrap();
            let engines = memory.engine_use();
            println!("{used:?} MiB, {engines:?}, read in {:?}", started.elapsed());
            assert!(used[0] > 0);
            assert!(started.elapsed() < Duration::from_millis(50));
            std::thread::sleep(Duration::from_millis(500));
        }
        // Nothing may be using the graphics card, so the list can be empty.
        assert!(memory.engine_use().is_some());
    }

    #[test]
    fn graphics_use_is_added_up_by_kind_and_program() {
        let engines = [
            ("pid_12_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 1.254),
            ("pid_12_luid_0x0_0x1_phys_0_eng_5_engtype_3D", 0.5),
            ("pid_12_luid_0x0_0x1_phys_0_eng_3_engtype_Copy", 0.001),
            ("pid_123_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 90.0),
            ("unknown", 5.0),
        ]
        .map(|(name, percent)| (name.to_owned(), percent));
        let usage = EngineUse::new(&engines, 12);
        assert_eq!(usage.clipzy, BTreeMap::from([("3D".to_owned(), 1.75)]));
        assert_eq!(
            usage.all_programs,
            BTreeMap::from([("3D".to_owned(), 91.75)])
        );
    }

    #[test]
    fn usage_reflects_memory_and_processor_time() {
        let before = Usage::now().unwrap();
        assert!(before.handles > 0 && before.working_set > 0);
        let started = Instant::now();
        let mut block = vec![1_u8; 64 * 1024 * 1024];
        while started.elapsed() < Duration::from_millis(100) {
            block
                .iter_mut()
                .for_each(|byte| *byte = byte.wrapping_mul(3));
        }
        let after = Usage::now().unwrap();
        std::hint::black_box(&block);
        assert!(after.private_bytes >= before.private_bytes + 32 * 1024 * 1024);
        assert!(after.processor_time > before.processor_time);
    }
}
