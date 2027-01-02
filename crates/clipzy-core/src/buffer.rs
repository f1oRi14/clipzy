use std::{
    borrow::Cow,
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use thiserror::Error;

#[derive(Debug, Clone, Copy)]
pub struct BufferLimits {
    pub retention_ms: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

impl BufferLimits {
    pub fn validate(self) -> Result<Self, BufferError> {
        if self.retention_ms == 0 || self.memory_bytes == 0 || self.disk_bytes == 0 {
            return Err(BufferError::InvalidLimits);
        }
        Ok(self)
    }
}

/// The folder of one recording. It stays while a clip is using its files, even if
/// capture restarted.
#[derive(Debug)]
struct TempSession {
    // Deletes the folder when nobody uses it any more.
    dir: tempfile::TempDir,
}

/// Counts the RAM of a segment until nobody uses it: a clip that is being saved can keep
/// segments that already left the replay.
#[derive(Debug)]
struct MemoryPayload {
    bytes: Box<[u8]>,
    byte_len: u64,
    usage: Arc<AtomicU64>,
}

impl MemoryPayload {
    fn new(bytes: Vec<u8>, usage: Arc<AtomicU64>) -> Arc<Self> {
        let byte_len = bytes.len() as u64;
        usage.fetch_add(byte_len, Ordering::AcqRel);
        Arc::new(Self {
            bytes: bytes.into_boxed_slice(),
            byte_len,
            usage,
        })
    }
}

impl Drop for MemoryPayload {
    fn drop(&mut self) {
        self.usage.fetch_sub(self.byte_len, Ordering::AcqRel);
    }
}

/// Deletes its file when neither the replay nor a clip uses it.
#[derive(Debug)]
struct DiskPayload {
    path: PathBuf,
    byte_len: u64,
    usage: Arc<AtomicU64>,
    _session: Arc<TempSession>,
}

impl Drop for DiskPayload {
    fn drop(&mut self) {
        if self.path.parent() == Some(self._session.dir.path()) {
            let _ = fs::remove_file(&self.path);
        }
        self.usage.fetch_sub(self.byte_len, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone)]
enum SegmentStorage {
    Memory(Arc<MemoryPayload>),
    Disk(Arc<DiskPayload>),
}

impl SegmentStorage {
    fn is_shared(&self) -> bool {
        match self {
            Self::Memory(payload) => Arc::strong_count(payload) > 1,
            Self::Disk(payload) => Arc::strong_count(payload) > 1,
        }
    }
}

#[derive(Debug, Clone)]
struct Segment {
    sequence: u64,
    recording: u32,
    start_ms: u64,
    duration_ms: u64,
    storage: SegmentStorage,
}

impl Segment {
    fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }
}

/// A piece of the replay, which stays available although the replay drops it.
#[derive(Debug, Clone)]
pub struct SegmentRef {
    pub sequence: u64,
    /// Changes when capture starts again. The format can change only there.
    pub recording: u32,
    pub start_ms: u64,
    pub duration_ms: u64,
    storage: SegmentStorage,
}

impl SegmentRef {
    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }

    /// Encoded size of the segment.
    pub fn byte_len(&self) -> u64 {
        match &self.storage {
            SegmentStorage::Memory(payload) => payload.byte_len,
            SegmentStorage::Disk(payload) => payload.byte_len,
        }
    }

    #[cfg(test)]
    fn is_disk_backed(&self) -> bool {
        matches!(&self.storage, SegmentStorage::Disk(_))
    }

    /// The encoded segment. Read one at a time: a long replay does not fit in memory.
    pub fn read_bytes(&self) -> Result<Cow<'_, [u8]>, BufferError> {
        match &self.storage {
            SegmentStorage::Memory(payload) => Ok(Cow::Borrowed(&payload.bytes)),
            SegmentStorage::Disk(payload) => {
                fs::read(&payload.path)
                    .map(Cow::Owned)
                    .map_err(|source| BufferError::Io {
                        path: payload.path.clone(),
                        source,
                    })
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BufferSnapshot {
    pub requested_start_ms: u64,
    pub requested_end_ms: u64,
    pub segments: Vec<SegmentRef>,
}

impl BufferSnapshot {
    /// The first part of the requested time without video.
    pub fn first_uncovered_interval_ms(&self) -> Option<(u64, u64)> {
        let mut covered_until = self.requested_start_ms;
        for segment in &self.segments {
            let segment_end = segment.end_ms();
            if segment_end <= covered_until {
                continue;
            }
            if segment.start_ms > covered_until {
                return Some((covered_until, segment.start_ms.min(self.requested_end_ms)));
            }
            covered_until = covered_until.max(segment_end);
            if covered_until >= self.requested_end_ms {
                return None;
            }
        }

        (covered_until < self.requested_end_ms).then_some((covered_until, self.requested_end_ms))
    }

    /// The part of this snapshot between two moments inside it.
    pub fn part(&self, start_ms: u64, end_ms: u64) -> Self {
        let segments: Vec<SegmentRef> = self
            .segments
            .iter()
            .filter(|segment| segment.end_ms() > start_ms && segment.start_ms < end_ms)
            .cloned()
            .collect();
        Self {
            requested_start_ms: start_ms,
            requested_end_ms: end_ms,
            segments,
        }
    }

    /// Whether there is video for all the requested time.
    pub fn is_complete(&self) -> bool {
        self.first_uncovered_interval_ms().is_none()
    }
}

/// The replay: encoded segments of about two seconds that can be played on their own.
///
/// The newest ones stay in RAM and the older ones go to a temporary folder. Those that a
/// clip is using count for the limits until the clip is saved.
///
/// Capture can stop for a moment and continue, for example when the main monitor
/// changes. Each of those recordings adds to the same timeline.
pub struct CircularBuffer {
    limits: BufferLimits,
    segments: VecDeque<Segment>,
    memory_usage: Arc<AtomicU64>,
    disk_usage: Arc<AtomicU64>,
    next_sequence: u64,
    recording: u32,
    last_end_ms: Option<u64>,
    /// The Windows clock (QPC) at the start of the timeline. The hotkey uses the same
    /// clock, so its moment can be found in the video.
    timeline_origin_100ns: Option<i64>,
    timeline_generation: u64,
    kept_from_ms: Option<u64>,
    session: Arc<TempSession>,
    storage_failing: bool,
    storage_failure: Option<BufferError>,
}

/// Longest interruption that a clip covers with the last image before it.
const LONGEST_COVERED_INTERRUPTION_MS: u64 = 10_000;

fn session_root() -> PathBuf {
    std::env::temp_dir().join("clipzy").join("buffer-sessions")
}

/// Deletes the replay cache left behind by clipzy processes that ended without
/// cleaning up, such as after a crash or power loss. `is_running` tells whether
/// a process id is still in use; those sessions are never touched. Returns the
/// number of removed sessions and bytes.
pub fn remove_abandoned_sessions(is_running: impl Fn(u32) -> bool) -> (u32, u64) {
    remove_abandoned_sessions_in(&session_root(), is_running)
}

fn remove_abandoned_sessions_in(root: &Path, is_running: impl Fn(u32) -> bool) -> (u32, u64) {
    let (mut sessions, mut bytes) = (0, 0);
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|name| name.strip_prefix("buffer-"))
            .and_then(|name| name.split('-').next())
            .and_then(|id| id.parse().ok());
        let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_directory || owner.is_none_or(&is_running) {
            continue;
        }
        // Delete only the files this buffer creates. Anything unexpected keeps
        // the directory in place, because `remove_dir` needs it to be empty.
        for file in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
            let name = file.file_name();
            let is_segment = name
                .to_str()
                .is_some_and(|name| name.starts_with("segment-") && name.ends_with(".bin"));
            let length = file.metadata().map_or(0, |metadata| metadata.len());
            if is_segment && fs::remove_file(file.path()).is_ok() {
                bytes += length;
            }
        }
        if fs::remove_dir(entry.path()).is_ok() {
            sessions += 1;
        }
    }
    (sessions, bytes)
}

impl CircularBuffer {
    pub fn new(limits: BufferLimits) -> Result<Self, BufferError> {
        let limits = limits.validate()?;
        let root = session_root();
        fs::create_dir_all(&root).map_err(|source| BufferError::Io {
            path: root.clone(),
            source,
        })?;

        let session_dir = tempfile::Builder::new()
            .prefix(&format!("buffer-{}-", std::process::id()))
            .tempdir_in(&root)
            .map_err(|source| BufferError::Io {
                path: root.clone(),
                source,
            })?;
        Ok(Self {
            limits,
            segments: VecDeque::new(),
            memory_usage: Arc::new(AtomicU64::new(0)),
            disk_usage: Arc::new(AtomicU64::new(0)),
            next_sequence: 0,
            recording: 0,
            last_end_ms: None,
            timeline_origin_100ns: None,
            timeline_generation: 0,
            kept_from_ms: None,
            session: Arc::new(TempSession { dir: session_dir }),
            storage_failing: false,
            storage_failure: None,
        })
    }

    pub fn memory_bytes(&self) -> u64 {
        self.memory_usage.load(Ordering::Acquire)
    }

    pub fn disk_bytes(&self) -> u64 {
        self.disk_usage.load(Ordering::Acquire)
    }

    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// End of the newest complete segment.
    pub fn latest_end_ms(&self) -> Option<u64> {
        self.last_end_ms
    }

    /// Changes when the replay is emptied and its timeline starts again.
    pub fn timeline_generation(&self) -> u64 {
        self.timeline_generation
    }

    /// Sets the start of the timeline. Only the first image does it.
    pub fn set_timeline_origin_100ns(&mut self, origin_100ns: i64) {
        self.timeline_origin_100ns.get_or_insert(origin_100ns);
    }

    /// The Windows clock at the start of the timeline.
    pub fn timeline_origin_100ns(&self) -> Option<i64> {
        self.timeline_origin_100ns
    }

    /// Converts a moment of the Windows clock to the timeline. `None` before it started.
    pub fn system_timestamp_to_elapsed_ms(&self, timestamp_100ns: i64) -> Option<u64> {
        let origin_100ns = self.timeline_origin_100ns?;
        let elapsed_100ns = timestamp_100ns.checked_sub(origin_100ns)?;
        if elapsed_100ns < 0 {
            return None;
        }
        u64::try_from(elapsed_100ns / 10_000).ok()
    }

    pub fn session_directory(&self) -> &Path {
        self.session.dir.path()
    }

    /// Empties the replay and starts a new timeline, for example after the PC sleeps.
    /// Clips that are being saved keep their segments.
    pub fn clear(&mut self) {
        self.segments.clear();
        self.last_end_ms = None;
        self.timeline_origin_100ns = None;
        self.timeline_generation = self.timeline_generation.wrapping_add(1);
    }

    /// Tells that the next segments come from a new encoder.
    pub fn start_recording(&mut self) {
        self.recording = self.recording.wrapping_add(1);
    }

    /// Keeps the last image of the previous recording on screen until the new one
    /// starts at `start_ms`, so a clip can contain both.
    fn cover_interruption(&mut self, start_ms: u64) {
        if let Some(last) = self.segments.back_mut()
            && last.recording != self.recording
            && start_ms > last.start_ms
            && start_ms <= last.end_ms() + LONGEST_COVERED_INTERRUPTION_MS
        {
            last.duration_ms = start_ms - last.start_ms;
            self.last_end_ms = Some(start_ms);
        }
    }

    /// Adds a segment. It must start with a keyframe, or the clip would begin broken.
    pub fn push_segment(
        &mut self,
        start_ms: u64,
        duration_ms: u64,
        starts_with_keyframe: bool,
        payload: Vec<u8>,
    ) -> Result<u64, BufferError> {
        if duration_ms == 0 || payload.is_empty() {
            return Err(BufferError::EmptySegment);
        }
        if !starts_with_keyframe {
            return Err(BufferError::SegmentMustStartWithKeyframe);
        }
        self.cover_interruption(start_ms);
        if self.last_end_ms.is_some_and(|last_end| start_ms < last_end) {
            return Err(BufferError::NonMonotonicTimestamp);
        }
        let end_ms = start_ms
            .checked_add(duration_ms)
            .ok_or(BufferError::TimestampOverflow)?;

        self.evict_before(end_ms.saturating_sub(self.limits.retention_ms));

        let storage = self.store(payload);

        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        self.last_end_ms = Some(end_ms);
        self.segments.push_back(Segment {
            sequence,
            recording: self.recording,
            start_ms,
            duration_ms,
            storage,
        });

        Ok(sequence)
    }

    /// The segments for a clip. They can start before the requested moment; the MP4
    /// hides what is left over.
    pub fn snapshot(
        &self,
        end_ms: u64,
        clip_duration_ms: u64,
    ) -> Result<BufferSnapshot, BufferError> {
        if clip_duration_ms == 0 {
            return Err(BufferError::InvalidSnapshotDuration);
        }

        self.snapshot_range(end_ms.saturating_sub(clip_duration_ms), end_ms)
    }

    /// Start of the uninterrupted footage that reaches the newest closed GOP.
    /// A clip that begins here or later has no holes.
    pub fn continuous_start_ms(&self) -> Option<u64> {
        let mut segments = self.segments.iter().rev();
        let mut start_ms = segments.next()?.start_ms;
        for segment in segments {
            if segment.end_ms() < start_ms {
                break;
            }
            start_ms = segment.start_ms;
        }
        Some(start_ms)
    }

    /// The segments between two moments. A clip that follows another one starts where
    /// that one ended.
    pub fn snapshot_range(
        &self,
        requested_start_ms: u64,
        requested_end_ms: u64,
    ) -> Result<BufferSnapshot, BufferError> {
        if requested_end_ms <= requested_start_ms {
            return Err(BufferError::InvalidSnapshotDuration);
        }

        let selected: Vec<SegmentRef> = self
            .segments
            .iter()
            .filter(|segment| {
                segment.end_ms() > requested_start_ms && segment.start_ms < requested_end_ms
            })
            .map(|segment| SegmentRef {
                sequence: segment.sequence,
                recording: segment.recording,
                start_ms: segment.start_ms,
                duration_ms: segment.duration_ms,
                storage: segment.storage.clone(),
            })
            .collect();
        if selected.is_empty() {
            return Err(BufferError::NoBufferedData);
        }

        Ok(BufferSnapshot {
            requested_start_ms,
            requested_end_ms,
            segments: selected,
        })
    }

    /// Keeps `payload`, moving older segments to disk to stay within the RAM
    /// budget. If the disk is full or fails, the oldest footage is dropped: a
    /// shorter replay is better than losing what is happening now.
    fn store(&mut self, payload: Vec<u8>) -> SegmentStorage {
        let byte_len = payload.len() as u64;
        let mut failure = None;
        let mut disk_storage = None;
        while self.memory_bytes().saturating_add(byte_len) > self.limits.memory_bytes {
            let error = match self.spill_oldest_memory_segment() {
                Ok(true) => continue,
                Ok(false) => match self.write_disk_segment(self.next_sequence, &payload) {
                    Ok(storage) => {
                        disk_storage = Some(storage);
                        break;
                    }
                    Err(error) => error,
                },
                Err(error) => error,
            };
            failure.get_or_insert(error);
            // Dropping a segment that a clip still uses would free nothing. RAM
            // goes over its budget until that clip is saved.
            if self
                .segments
                .front()
                .is_none_or(|oldest| oldest.storage.is_shared())
            {
                break;
            }
            self.segments.pop_front();
        }

        let failed = failure.is_some();
        if failed && !self.storage_failing {
            self.storage_failure = failure;
        }
        self.storage_failing = failed;
        disk_storage.unwrap_or_else(|| {
            SegmentStorage::Memory(MemoryPayload::new(payload, Arc::clone(&self.memory_usage)))
        })
    }

    /// Why the replay started to lose its oldest footage. Reported once per
    /// failure, not once per segment.
    pub fn take_storage_failure(&mut self) -> Option<BufferError> {
        self.storage_failure.take()
    }

    /// Programs that clean the temporary files can delete the folder while it is
    /// empty, or with everything inside. Footage that is gone leaves the replay, because
    /// a clip with it could not be saved.
    fn restore_session_directory(&mut self) {
        let directory = self.session.dir.path();
        if directory.is_dir() || fs::create_dir_all(directory).is_err() {
            return;
        }
        while let Some(SegmentStorage::Disk(payload)) =
            self.segments.front().map(|segment| &segment.storage)
            && !payload.path.exists()
        {
            self.segments.pop_front();
        }
    }

    fn spill_oldest_memory_segment(&mut self) -> Result<bool, BufferError> {
        self.restore_session_directory();
        let Some(index) = self
            .segments
            .iter()
            .position(|segment| matches!(&segment.storage, SegmentStorage::Memory(_)))
        else {
            return Ok(false);
        };

        let segment = &self.segments[index];
        let SegmentStorage::Memory(memory_payload) = &segment.storage else {
            return Ok(false);
        };
        let disk_payload = self.write_disk_segment(segment.sequence, &memory_payload.bytes)?;

        // A clip may still be using it, so its RAM is released later.
        self.segments[index].storage = disk_payload;
        Ok(true)
    }

    fn write_disk_segment(
        &self,
        sequence: u64,
        bytes: &[u8],
    ) -> Result<SegmentStorage, BufferError> {
        let byte_len = bytes.len() as u64;
        let used = self.disk_bytes();
        if used.saturating_add(byte_len) > self.limits.disk_bytes {
            return Err(BufferError::DiskBudgetExceeded {
                required: byte_len,
                available: self.limits.disk_bytes.saturating_sub(used),
            });
        }

        let path = self
            .session
            .dir
            .path()
            .join(format!("segment-{sequence:010}.bin"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|source| BufferError::Io {
                path: path.clone(),
                source,
            })?;

        if let Err(source) = file.write_all(bytes) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(BufferError::Io { path, source });
        }
        // Not forced to the disk: these files are temporary and it would slow down the
        // game.
        drop(file);

        self.disk_usage.fetch_add(byte_len, Ordering::AcqRel);
        Ok(SegmentStorage::Disk(Arc::new(DiskPayload {
            path,
            byte_len,
            usage: Arc::clone(&self.disk_usage),
            _session: Arc::clone(&self.session),
        })))
    }

    /// Keeps what a clip needs from this moment on while it waits for its last video.
    pub fn keep_from(&mut self, start_ms: Option<u64>) {
        self.kept_from_ms = start_ms;
    }

    fn evict_before(&mut self, cutoff_ms: u64) {
        let cutoff_ms = cutoff_ms.min(self.kept_from_ms.unwrap_or(u64::MAX));
        while self
            .segments
            .front()
            .is_some_and(|segment| segment.end_ms() <= cutoff_ms)
        {
            self.segments.pop_front();
            // Each segment releases its own memory and file.
        }
    }
}

#[derive(Debug, Error)]
pub enum BufferError {
    #[error("buffer limits must all be greater than zero")]
    InvalidLimits,
    #[error("encoded segment is empty or has zero duration")]
    EmptySegment,
    #[error("every stored segment must start with a keyframe")]
    SegmentMustStartWithKeyframe,
    #[error("segment timestamps must be monotonic and non-overlapping")]
    NonMonotonicTimestamp,
    #[error("segment timestamp overflow")]
    TimestampOverflow,
    #[error("disk buffer is full: need {required} bytes, only {available} remain")]
    DiskBudgetExceeded { required: u64, available: u64 },
    #[error("there is not enough buffered video to build a clip")]
    NoBufferedData,
    #[error("clip duration must be greater than zero")]
    InvalidSnapshotDuration,
    #[error("temporary segment I/O failed at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> BufferLimits {
        BufferLimits {
            retention_ms: 10_000,
            memory_bytes: 5,
            disk_bytes: 100,
        }
    }

    #[test]
    fn only_abandoned_replay_caches_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let session = |name: &str, files: &[&str]| {
            let directory = root.path().join(name);
            fs::create_dir(&directory).unwrap();
            for file in files {
                fs::write(directory.join(file), [0; 10]).unwrap();
            }
            directory
        };
        let running = session("buffer-10-abc", &["segment-0000000001.bin"]);
        let abandoned = session(
            "buffer-20-abc",
            &["segment-0000000001.bin", "segment-0000000002.bin"],
        );
        let empty = session("buffer-21-x-y", &[]);
        let foreign_file = session("buffer-22-abc", &["segment-1.bin", "notes.txt"]);
        let unrelated = session("other", &["segment-0000000001.bin"]);
        let malformed = session("buffer-abc", &["segment-0000000001.bin"]);

        let removed = remove_abandoned_sessions_in(root.path(), |id| id == 10);
        assert_eq!(removed, (2, 30));
        assert!(!abandoned.exists() && !empty.exists());
        assert!(running.join("segment-0000000001.bin").exists());
        assert!(foreign_file.join("notes.txt").exists());
        assert!(unrelated.join("segment-0000000001.bin").exists());
        assert!(malformed.join("segment-0000000001.bin").exists());

        let missing = root.path().join("missing");
        assert_eq!(remove_abandoned_sessions_in(&missing, |_| false), (0, 0));
    }

    #[test]
    fn continuous_footage_starts_after_the_last_gap() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        assert_eq!(buffer.continuous_start_ms(), None);
        buffer.push_segment(0, 1_000, true, vec![1]).unwrap();
        buffer.push_segment(1_000, 1_000, true, vec![2]).unwrap();
        assert_eq!(buffer.continuous_start_ms(), Some(0));
        buffer.push_segment(2_500, 1_000, true, vec![3]).unwrap();
        buffer.push_segment(3_500, 1_000, true, vec![4]).unwrap();
        assert_eq!(buffer.continuous_start_ms(), Some(2_500));
        assert!(buffer.snapshot_range(2_500, 4_200).unwrap().is_complete());
        assert!(!buffer.snapshot_range(2_400, 4_200).unwrap().is_complete());
    }

    #[test]
    fn a_clip_continues_across_a_short_interruption() {
        let mut buffer = CircularBuffer::new(BufferLimits {
            retention_ms: 60_000,
            ..limits()
        })
        .unwrap();
        buffer.push_segment(0, 1_000, true, vec![1]).unwrap();
        buffer.push_segment(1_000, 400, true, vec![2]).unwrap();
        buffer.start_recording();
        buffer.push_segment(3_500, 1_000, true, vec![3]).unwrap();
        assert_eq!(buffer.continuous_start_ms(), Some(0));

        let clip = buffer.snapshot_range(500, 4_200).unwrap();
        assert!(clip.is_complete());
        let recordings: Vec<_> = clip.segments.iter().map(|gop| gop.recording).collect();
        assert_eq!(recordings, [0, 0, 1]);
        assert_eq!(clip.segments[1].end_ms(), 3_500);

        let (before, after) = (clip.part(500, 3_500), clip.part(3_500, 4_200));
        assert!(before.is_complete() && after.is_complete());
        assert_eq!((before.segments.len(), after.segments.len()), (2, 1));

        // A new encoder can start slightly before the end of the last image.
        buffer.start_recording();
        buffer.push_segment(4_490, 1_000, true, vec![4]).unwrap();
        assert_eq!(buffer.continuous_start_ms(), Some(0));

        buffer.start_recording();
        buffer.push_segment(20_000, 1_000, true, vec![5]).unwrap();
        assert_eq!(buffer.continuous_start_ms(), Some(20_000));
    }

    #[test]
    fn every_buffer_has_its_own_folder() {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    let buffer = CircularBuffer::new(limits()).unwrap();
                    buffer.session_directory().to_path_buf()
                })
            })
            .collect();

        let paths: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();

        for left in 0..paths.len() {
            for right in (left + 1)..paths.len() {
                assert_ne!(paths[left], paths[right]);
            }
        }
    }

    #[test]
    fn spills_old_segments_to_disk_when_ram_budget_is_reached() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(0, 1_000, true, b"1234".to_vec())
            .unwrap();
        buffer
            .push_segment(1_000, 1_000, true, b"5678".to_vec())
            .unwrap();

        assert_eq!(buffer.memory_bytes(), 4);
        assert_eq!(buffer.disk_bytes(), 4);
        let snapshot = buffer.snapshot(2_000, 2_000).unwrap();
        assert!(snapshot.segments[0].is_disk_backed());
        assert_eq!(*snapshot.segments[0].read_bytes().unwrap(), *b"1234");
    }

    #[test]
    fn evicts_segments_older_than_retention_window() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(0, 1_000, true, b"old".to_vec())
            .unwrap();
        buffer
            .push_segment(10_000, 1_000, true, b"new".to_vec())
            .unwrap();

        assert_eq!(buffer.segment_count(), 1);
        assert_eq!(buffer.snapshot(11_000, 1_000).unwrap().segments.len(), 1);
    }

    #[test]
    fn rejects_non_keyframe_segment_starts() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        let result = buffer.push_segment(0, 1_000, false, b"data".to_vec());
        assert!(matches!(
            result,
            Err(BufferError::SegmentMustStartWithKeyframe)
        ));
    }

    #[test]
    fn rejects_out_of_order_segments() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(1_000, 1_000, true, b"first".to_vec())
            .unwrap();
        let result = buffer.push_segment(900, 1_000, true, b"second".to_vec());
        assert!(matches!(result, Err(BufferError::NonMonotonicTimestamp)));
    }

    #[test]
    fn never_exceeds_disk_budget() {
        let mut small = CircularBuffer::new(BufferLimits {
            retention_ms: 10_000,
            memory_bytes: 1,
            disk_bytes: 3,
        })
        .unwrap();
        small.push_segment(0, 1_000, true, b"12".to_vec()).unwrap();
        assert!(small.take_storage_failure().is_none());
        small
            .push_segment(1_000, 1_000, true, b"34".to_vec())
            .unwrap();
        assert!(small.disk_bytes() <= 3);
        assert_eq!(small.continuous_start_ms(), Some(1_000));
        assert!(matches!(
            small.take_storage_failure(),
            Some(BufferError::DiskBudgetExceeded { .. })
        ));
        // The same failure is not reported again.
        small
            .push_segment(2_000, 1_000, true, b"56".to_vec())
            .unwrap();
        assert!(small.take_storage_failure().is_none());
    }

    /// Leaves a file where the folder was, so that nothing can be created there.
    fn break_disk(buffer: &CircularBuffer) -> PathBuf {
        let path = buffer.session_directory().to_owned();
        fs::remove_dir_all(&path).unwrap();
        fs::write(&path, b"").unwrap();
        path
    }

    #[test]
    fn a_deleted_folder_is_created_again() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        for second in 0..5 {
            buffer
                .push_segment(second * 1_000, 1_000, true, b"12".to_vec())
                .unwrap();
        }
        let on_disk = |buffer: &CircularBuffer| buffer.disk_bytes() / 2;
        let lost = on_disk(&buffer);
        assert!(lost > 0);

        fs::remove_dir_all(buffer.session_directory()).unwrap();
        for second in 5..8 {
            buffer
                .push_segment(second * 1_000, 1_000, true, b"34".to_vec())
                .unwrap();
        }
        assert!(buffer.take_storage_failure().is_none());
        assert_eq!(on_disk(&buffer), 3);
        // Only what was deleted is missing.
        assert_eq!(buffer.continuous_start_ms(), Some(lost * 1_000));
        let clip = buffer.snapshot_range(lost * 1_000, 8_000).unwrap();
        assert!(clip.segments.iter().all(|gop| gop.read_bytes().is_ok()));
    }

    #[test]
    fn newest_footage_survives_when_the_disk_stops_working() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        let mut second = 0;
        let mut push = |buffer: &mut CircularBuffer| {
            let result = buffer.push_segment(second * 1_000, 1_000, true, b"12".to_vec());
            second += 1;
            result.map(|_| second * 1_000)
        };
        for _ in 0..5 {
            push(&mut buffer).unwrap();
        }
        assert!(buffer.disk_bytes() > 0);

        let blocker = break_disk(&buffer);
        for _ in 0..5 {
            let end_ms = push(&mut buffer).unwrap();
            assert_eq!(buffer.latest_end_ms(), Some(end_ms));
            assert!(buffer.memory_bytes() <= 5);
            let start_ms = buffer.continuous_start_ms().unwrap();
            let clip = buffer.snapshot_range(start_ms, end_ms).unwrap();
            assert!(clip.is_complete());
            assert!(clip.segments.iter().all(|gop| gop.read_bytes().is_ok()));
        }
        fs::remove_file(blocker).unwrap();
    }

    #[test]
    fn a_clip_being_saved_keeps_its_footage_without_a_working_disk() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        for second in 0..2 {
            buffer
                .push_segment(second * 1_000, 1_000, true, b"12".to_vec())
                .unwrap();
        }
        let clip = buffer.snapshot_range(0, 2_000).unwrap();
        let blocker = break_disk(&buffer);
        for second in 2..5 {
            buffer
                .push_segment(second * 1_000, 1_000, true, b"34".to_vec())
                .unwrap();
        }
        // Nothing was lost while the clip was being saved.
        assert_eq!(buffer.continuous_start_ms(), Some(0));
        assert!(clip.segments.iter().all(|gop| gop.read_bytes().is_ok()));

        drop(clip);
        buffer
            .push_segment(5_000, 1_000, true, b"56".to_vec())
            .unwrap();
        assert!(buffer.memory_bytes() <= 5);
        assert_eq!(buffer.latest_end_ms(), Some(6_000));
        fs::remove_file(blocker).unwrap();
    }

    #[test]
    fn latest_end_tracks_the_most_recent_closed_gop() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        assert_eq!(buffer.latest_end_ms(), None);
        buffer.push_segment(0, 1_000, true, vec![1, 2, 3]).unwrap();
        assert_eq!(buffer.latest_end_ms(), Some(1_000));
        buffer
            .push_segment(1_000, 1_000, true, vec![4, 5, 6])
            .unwrap();
        assert_eq!(buffer.latest_end_ms(), Some(2_000));
    }

    #[test]
    fn a_snapshot_keeps_its_files() {
        let snapshot;
        let session_path;
        {
            let mut buffer = CircularBuffer::new(limits()).unwrap();
            session_path = buffer.session_directory().to_path_buf();
            buffer
                .push_segment(0, 1_000, true, b"123456".to_vec())
                .unwrap();
            snapshot = buffer.snapshot(1_000, 1_000).unwrap();
            buffer
                .push_segment(10_000, 1_000, true, b"later".to_vec())
                .unwrap();
            assert!(session_path.exists());
        }
        assert!(session_path.exists());
        assert_eq!(*snapshot.segments[0].read_bytes().unwrap(), *b"123456");
        drop(snapshot);
        assert!(!session_path.exists());
    }

    #[test]
    fn snapshot_pinned_memory_still_counts_against_ram_budget() {
        let mut buffer = CircularBuffer::new(BufferLimits {
            retention_ms: 10_000,
            memory_bytes: 5,
            disk_bytes: 100,
        })
        .unwrap();
        buffer
            .push_segment(0, 1_000, true, b"1234".to_vec())
            .unwrap();
        let snapshot = buffer.snapshot(1_000, 1_000).unwrap();
        buffer
            .push_segment(10_000, 1_000, true, b"abcd".to_vec())
            .unwrap();

        assert_eq!(
            buffer.memory_bytes(),
            4,
            "the first payload is still snapshot-pinned"
        );
        assert_eq!(
            buffer.disk_bytes(),
            4,
            "the newer payload must spill to disk"
        );
        assert_eq!(*snapshot.segments[0].read_bytes().unwrap(), *b"1234");
    }

    #[test]
    fn contiguous_segments_cover_the_requested_snapshot() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(0, 1_000, true, b"first".to_vec())
            .unwrap();
        buffer
            .push_segment(1_000, 1_000, true, b"second".to_vec())
            .unwrap();
        let snapshot = buffer.snapshot(2_000, 2_000).unwrap();
        assert!(snapshot.is_complete());
    }

    #[test]
    fn reports_gaps_inside_a_snapshot_as_incomplete() {
        let snapshot = BufferSnapshot {
            requested_start_ms: 0,
            requested_end_ms: 2_000,
            segments: vec![
                SegmentRef {
                    sequence: 0,
                    recording: 0,
                    start_ms: 0,
                    duration_ms: 500,
                    storage: SegmentStorage::Memory(MemoryPayload::new(
                        b"a".to_vec(),
                        Arc::new(AtomicU64::new(0)),
                    )),
                },
                SegmentRef {
                    sequence: 1,
                    recording: 0,
                    start_ms: 1_000,
                    duration_ms: 1_000,
                    storage: SegmentStorage::Memory(MemoryPayload::new(
                        b"b".to_vec(),
                        Arc::new(AtomicU64::new(0)),
                    )),
                },
            ],
        };
        assert!(!snapshot.is_complete());
        assert_eq!(snapshot.first_uncovered_interval_ms(), Some((500, 1_000)));
    }

    #[test]
    fn reports_missing_snapshot_edges_as_uncovered_intervals() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(1_000, 500, true, b"middle".to_vec())
            .unwrap();
        let snapshot = buffer.snapshot(2_000, 2_000).unwrap();
        assert_eq!(snapshot.first_uncovered_interval_ms(), Some((0, 1_000)));
    }

    #[test]
    fn a_waiting_clip_keeps_its_first_video() {
        let mut buffer = CircularBuffer::new(BufferLimits {
            retention_ms: 2_000,
            memory_bytes: 1_000,
            disk_bytes: 1_000,
        })
        .unwrap();
        let push = |buffer: &mut CircularBuffer, second: u64| {
            buffer
                .push_segment(second * 1_000, 1_000, true, vec![1])
                .unwrap();
        };
        push(&mut buffer, 0);
        push(&mut buffer, 1);
        buffer.keep_from(Some(500));
        for second in 2..6 {
            push(&mut buffer, second);
        }
        assert!(buffer.snapshot_range(500, 5_500).unwrap().is_complete());

        buffer.keep_from(None);
        push(&mut buffer, 6);
        assert_eq!(buffer.continuous_start_ms(), Some(5_000));
    }

    #[test]
    fn snapshot_range_starts_after_the_last_clip() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        for index in 0..6u64 {
            buffer
                .push_segment(index * 1_000, 1_000, true, vec![index as u8 + 1])
                .unwrap();
        }

        let first = buffer.snapshot_range(0, 3_000).unwrap();
        let second = buffer.snapshot_range(3_000, 6_000).unwrap();

        assert!(first.is_complete());
        assert!(second.is_complete());
        assert_eq!(
            first.segments.last().unwrap().end_ms(),
            second.requested_start_ms
        );
        assert_eq!(first.segments.last().unwrap().end_ms(), 3_000);
        assert_eq!(second.segments.first().unwrap().start_ms, 3_000);
        assert_eq!(
            second
                .segments
                .iter()
                .map(|segment| segment.sequence)
                .collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
    }

    #[test]
    fn snapshot_range_rejects_an_empty_or_reversed_interval() {
        let buffer = CircularBuffer::new(limits()).unwrap();
        assert!(matches!(
            buffer.snapshot_range(1_000, 1_000),
            Err(BufferError::InvalidSnapshotDuration)
        ));
        assert!(matches!(
            buffer.snapshot_range(2_000, 1_000),
            Err(BufferError::InvalidSnapshotDuration)
        ));
    }

    #[test]
    fn clearing_ring_advances_timeline_generation() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        let initial_generation = buffer.timeline_generation();
        buffer.clear();
        assert_eq!(buffer.timeline_generation(), initial_generation + 1);
    }

    #[test]
    fn system_timestamp_maps_to_the_relative_capture_clock() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        assert_eq!(buffer.system_timestamp_to_elapsed_ms(12_345_678), None);

        buffer.set_timeline_origin_100ns(10_000_000);
        assert_eq!(buffer.system_timestamp_to_elapsed_ms(12_345_678), Some(234));
        assert_eq!(buffer.system_timestamp_to_elapsed_ms(9_999_999), None);
    }

    #[test]
    fn clearing_the_buffer_resets_its_absolute_clock_origin() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer.set_timeline_origin_100ns(10_000_000);
        assert_eq!(
            buffer.system_timestamp_to_elapsed_ms(20_000_000),
            Some(1_000)
        );

        buffer.clear();
        assert_eq!(buffer.system_timestamp_to_elapsed_ms(20_000_000), None);
        buffer.set_timeline_origin_100ns(20_000_000);
        assert_eq!(buffer.system_timestamp_to_elapsed_ms(20_000_000), Some(0));
    }

    #[test]
    fn clearing_starts_a_new_timeline() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(0, 1_000, true, b"first".to_vec())
            .unwrap();
        assert_eq!(buffer.segment_count(), 1);

        buffer.clear();

        assert_eq!(buffer.segment_count(), 0);
        assert_eq!(buffer.memory_bytes(), 0);
        assert_eq!(buffer.disk_bytes(), 0);
        // The new encoder starts again from zero.
        buffer
            .push_segment(0, 1_000, true, b"replacement".to_vec())
            .unwrap();
        assert_eq!(buffer.segment_count(), 1);
    }

    #[test]
    fn clearing_ring_does_not_invalidate_already_pinned_snapshots() {
        let mut buffer = CircularBuffer::new(limits()).unwrap();
        buffer
            .push_segment(0, 1_000, true, b"data".to_vec())
            .unwrap();
        let snapshot = buffer.snapshot(1_000, 1_000).unwrap();

        buffer.clear();

        assert_eq!(buffer.segment_count(), 0);
        // The snapshot still uses it.
        assert_eq!(buffer.memory_bytes(), b"data".len() as u64);
        assert_eq!(*snapshot.segments[0].read_bytes().unwrap(), *b"data");
        drop(snapshot);
        assert_eq!(buffer.memory_bytes(), 0);
    }

    #[test]
    fn removes_its_session_folder_after_all_snapshots_are_dropped() {
        let session_path;
        {
            let buffer = CircularBuffer::new(limits()).unwrap();
            session_path = buffer.session_directory().to_path_buf();
            assert!(session_path.exists());
        }
        assert!(!session_path.exists());
    }
}
