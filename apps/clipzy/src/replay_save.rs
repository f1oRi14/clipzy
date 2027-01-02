//! From the hotkey to the saved clip.
//!
//! The hotkey thread chooses the part of the replay and queues it. Another
//! thread writes the file, so neither the game nor the window waits for the disk.

use parking_lot::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use clipzy_core::{
    AppConfig, AudioBuffer, AudioSnapshot, BufferSnapshot, CircularBuffer, SaveCooldown, SegmentRef,
};
use slint::ComponentHandle;
use windows::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

use crate::{
    AppWindow,
    clip_folder::{
        FolderProblem, SaveFailure, SavedIn, save_with_desktop_fallback, unused_clip_path,
    },
    encoded_segment::segment_format,
    notification::{Notice, Notifier},
    remux::{self, RemuxReport},
};

const SAVE_QUEUE_CAPACITY: usize = 2;
const SAVE_COOLDOWN: Duration = Duration::from_secs(1);
const GOP_FINALIZATION_TIMEOUT: Duration = Duration::from_secs(5);
const GOP_FINALIZATION_POLL_INTERVAL: Duration = Duration::from_millis(8);
/// Shortest first clip worth saving. Right after capture starts there is
/// nothing useful to keep yet.
const MINIMUM_FIRST_CLIP_MS: u64 = 1_000;
static STATUS_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct ReplaySaveState {
    pub buffer: Option<Arc<Mutex<CircularBuffer>>>,
    pub system_audio_buffer: Option<Arc<Mutex<AudioBuffer>>>,
    pub microphone_audio_buffer: Option<Arc<Mutex<AudioBuffer>>>,
    pub duration_ms: u64,
    pub system_audio_volume_percent: u8,
    pub microphone_volume_percent: u8,
    pub save_directory: PathBuf,
    pub ready: bool,
    /// Shared across hotkey-listener replacements so changing the shortcut
    /// does not reset cooldown or consecutive-clip continuity.
    save_progress: Arc<Mutex<ReplaySaveProgress>>,
}

#[derive(Default)]
struct ReplaySaveProgress {
    cooldown: SaveCooldown,
    cursor: Option<ReplayCursor>,
}

struct ReplayCursor {
    buffer: Weak<Mutex<CircularBuffer>>,
    timeline_generation: u64,
    end_ms: u64,
}

impl ReplaySaveState {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            buffer: None,
            system_audio_buffer: None,
            microphone_audio_buffer: None,
            duration_ms: u64::from(config.clip_seconds) * 1_000,
            system_audio_volume_percent: config.system_audio_volume_percent,
            microphone_volume_percent: config.microphone_volume_percent,
            save_directory: config.save_directory.clone(),
            ready: false,
            save_progress: Arc::new(Mutex::new(ReplaySaveProgress::default())),
        }
    }

    pub fn update(
        &mut self,
        config: &AppConfig,
        buffer: Option<Arc<Mutex<CircularBuffer>>>,
        audio_buffers: Option<(Arc<Mutex<AudioBuffer>>, Arc<Mutex<AudioBuffer>>)>,
    ) {
        self.duration_ms = u64::from(config.clip_seconds) * 1_000;
        self.system_audio_volume_percent = config.system_audio_volume_percent;
        self.microphone_volume_percent = config.microphone_volume_percent;
        self.save_directory = config.save_directory.clone();
        self.ready = buffer.is_some();
        self.buffer = buffer;
        self.system_audio_buffer = audio_buffers.as_ref().map(|buffers| Arc::clone(&buffers.0));
        self.microphone_audio_buffer = audio_buffers.map(|buffers| buffers.1);
    }

    fn records_to(&self, buffer: &Arc<Mutex<CircularBuffer>>) -> bool {
        self.ready
            && self
                .buffer
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, buffer))
    }
}

pub type SharedReplaySaveState = Arc<Mutex<ReplaySaveState>>;

pub(crate) struct SaveJob {
    pub(crate) snapshot: BufferSnapshot,
    pub(crate) system_audio: Option<AudioSnapshot>,
    pub(crate) microphone_audio: Option<AudioSnapshot>,
    pub(crate) system_audio_volume_percent: u8,
    pub(crate) microphone_volume_percent: u8,
    pub(crate) output_path: PathBuf,
}

impl SaveJob {
    /// The size and the encoder cannot change inside one MP4. If the new main
    /// monitor needs others, its part of the replay goes to a clip of its own.
    fn split_by_format(self) -> Vec<Self> {
        let segments = &self.snapshot.segments;
        let format = |segment: &SegmentRef| {
            let bytes = segment.read_bytes().ok()?;
            segment_format(&bytes).ok()
        };
        let mut starts = vec![self.snapshot.requested_start_ms];
        for pair in segments.windows(2) {
            if pair[0].recording != pair[1].recording && format(&pair[0]) != format(&pair[1]) {
                starts.push(pair[1].start_ms);
            }
        }
        if starts.len() == 1 {
            return vec![self];
        }

        let ends = starts[1..].iter().chain([&self.snapshot.requested_end_ms]);
        let mut parts: Vec<(u64, u64)> = starts.iter().zip(ends).map(|(s, e)| (*s, *e)).collect();
        let longest_ms = parts.iter().map(|(start, end)| end - start).max();
        parts.retain(|(start, end)| {
            end - start >= MINIMUM_FIRST_CLIP_MS || Some(end - start) == longest_ms
        });
        tracing::info!(
            ?parts,
            "The video format changed; saving each part as a clip"
        );
        parts
            .into_iter()
            .map(|(start_ms, end_ms)| self.part(start_ms, end_ms))
            .collect()
    }

    fn part(&self, start_ms: u64, end_ms: u64) -> Self {
        let sound = |audio: &Option<AudioSnapshot>| {
            let audio = audio.as_ref()?;
            let [start_100ns, end_100ns] = [start_ms, end_ms].map(|ms| {
                let elapsed_ms = ms - self.snapshot.requested_start_ms;
                audio.requested_start_100ns + (elapsed_ms * 10_000) as i64
            });
            audio.part(start_100ns, end_100ns)
        };
        Self {
            snapshot: self.snapshot.part(start_ms, end_ms),
            system_audio: sound(&self.system_audio),
            microphone_audio: sound(&self.microphone_audio),
            output_path: self.output_path.clone(),
            ..*self
        }
    }

    /// Space the finished MP4 needs, with a margin for its metadata.
    fn required_bytes(&self) -> u64 {
        const AUDIO_BYTES_PER_MS: u64 = 24;
        const MARGIN_BYTES: u64 = 4 * 1024 * 1024;
        self.snapshot
            .segments
            .iter()
            .map(|segment| segment.byte_len() + segment.duration_ms * AUDIO_BYTES_PER_MS)
            .sum::<u64>()
            + MARGIN_BYTES
    }

    /// Saves the clip in the chosen folder or, if that fails, on the desktop.
    /// Only a clip that cannot be saved with sound in either place is saved
    /// without it.
    pub(crate) fn save(
        &self,
        desktop: Option<&Path>,
    ) -> Result<(RemuxReport, SavedIn), SaveFailure> {
        // The other part of a split clip may have this name already.
        let output_path = unused_clip_path(
            self.output_path.parent().unwrap_or(Path::new("")),
            &self
                .output_path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy(),
        );
        let save = |system_audio, microphone_audio| {
            save_with_desktop_fallback(&output_path, desktop, self.required_bytes(), |path| {
                crate::thread_priority::at_game_priority(|| {
                    remux::remux_snapshot(
                        &self.snapshot,
                        system_audio,
                        microphone_audio,
                        path,
                        self.system_audio_volume_percent,
                        self.microphone_volume_percent,
                    )
                })
            })
        };
        let result = save(self.system_audio.as_ref(), self.microphone_audio.as_ref());
        match result {
            Err(failure) if self.system_audio.is_some() || self.microphone_audio.is_some() => {
                tracing::error!(
                    problem = ?failure.problem,
                    error = %failure.details,
                    "The clip could not be saved with sound; trying without it"
                );
                save(None, None)
            }
            result => result,
        }
    }
}

/// `on_folder_problem` runs on the worker thread after a clip could not be
/// saved in the chosen folder.
pub(crate) fn start_worker(
    weak_ui: slint::Weak<AppWindow>,
    notifier: Notifier,
    on_folder_problem: impl Fn() + Send + 'static,
) -> std::io::Result<(SyncSender<SaveJob>, JoinHandle<()>)> {
    let (sender, receiver) = mpsc::sync_channel::<SaveJob>(SAVE_QUEUE_CAPACITY);
    let worker = thread::Builder::new()
        .name("clipzy-replay-save".to_owned())
        .spawn(move || {
            for job in receiver.into_iter().flat_map(SaveJob::split_by_format) {
                tracing::info!(
                    output_path = %job.output_path.display(),
                    segment_count = job.snapshot.segments.len(),
                    requested_start_ms = job.snapshot.requested_start_ms,
                    requested_end_ms = job.snapshot.requested_end_ms,
                    system_audio_chunks = job.system_audio.as_ref().map_or(0, |audio| audio.chunks.len()),
                    microphone_audio_chunks = job.microphone_audio.as_ref().map_or(0, |audio| audio.chunks.len()),
                    "Saving a clip"
                );
                publish_status(&weak_ui, "SAVING REPLAY...", false);
                let remux_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    job.save(clipzy_core::desktop_directory().as_deref())
                }));
                match remux_result {
                    Ok(Ok((report, saved_in))) => {
                        tracing::info!(
                            path = %report.output_path.display(),
                            ?saved_in,
                            bytes = report.bytes_written,
                            duration_ms = report.duration_ms,
                            samples = report.samples_written,
                            audio_samples = report.audio_samples,
                            presented_samples = report.presented_samples,
                            max_visible_frame_gap_ms =
                                report.max_visible_frame_gap_100ns as f64 / 10_000.0,
                            "Clip saved"
                        );
                        let (status, notice) = match saved_in {
                            SavedIn::ChosenFolder => {
                                let duration_ms = report.duration_ms;
                                ("REPLAY SAVED", Notice::Saved { duration_ms })
                            },
                            SavedIn::Desktop => {
                                on_folder_problem();
                                ("SAVED TO DESKTOP", Notice::SavedToDesktop)
                            }
                        };
                        publish_status(&weak_ui, status, true);
                        notifier.notify(notice);
                    }
                    Ok(Err(failure)) => {
                        tracing::error!(
                            path = %job.output_path.display(),
                            problem = ?failure.problem,
                            error = %failure.details,
                            "The clip could not be saved"
                        );
                        on_folder_problem();
                        let (status, notice) = match failure.problem {
                            Some(FolderProblem::DiskFull) => ("DISK FULL", Notice::DiskFull),
                            Some(FolderProblem::Unavailable) | None => {
                                ("SAVE FAILED", Notice::Failed)
                            }
                        };
                        publish_status(&weak_ui, status, true);
                        notifier.notify(notice);
                    }
                    Err(payload) => {
                        let panic_message = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unknown panic");
                        tracing::error!(
                            path = %job.output_path.display(),
                            panic = panic_message,
                            "Saving the clip panicked"
                        );
                        publish_status(&weak_ui, "SAVE FAILED", true);
                        notifier.notify(Notice::Failed);
                    }
                }
            }
        })?;
    Ok((sender, worker))
}

/// Runs on the hotkey thread. It waits for the encoder to reach the moment the
/// key was pressed and then keeps that part of the replay for the save thread.
pub(crate) fn request_save(
    state: &SharedReplaySaveState,
    sender: &SyncSender<SaveJob>,
    weak_ui: &slint::Weak<AppWindow>,
    hotkey_timestamp_100ns: Option<i64>,
    pressed_at: Instant,
) {
    let result = queue_clip(state, sender, weak_ui, hotkey_timestamp_100ns, pressed_at);
    if let Err(status) = result {
        publish_status(weak_ui, status, true);
    }
}

/// The error is the status that the window shows.
fn queue_clip(
    state: &SharedReplaySaveState,
    sender: &SyncSender<SaveJob>,
    weak_ui: &slint::Weak<AppWindow>,
    hotkey_timestamp_100ns: Option<i64>,
    pressed_at: Instant,
) -> Result<(), &'static str> {
    let hotkey_timestamp_100ns = hotkey_timestamp_100ns.ok_or("CAPTURE CLOCK ERROR")?;
    let clip_time = current_local_clip_timestamp();
    let current = state.lock().clone();

    // Held until the clip is queued, so two presses cannot take the same part.
    let mut progress = current.save_progress.lock();
    if let Some(remaining) = progress.cooldown.remaining_at(pressed_at, SAVE_COOLDOWN) {
        tracing::debug!(
            remaining_ms = remaining.as_millis() as u64,
            "Hotkey ignored: a clip was saved just now"
        );
        return Ok(());
    }

    let buffer = current
        .buffer
        .as_ref()
        .filter(|_| current.ready)
        .ok_or("CAPTURE UNAVAILABLE")?;
    let (pressed_ms, generation) = {
        let mut buffer = buffer.lock();
        let Some(pressed_ms) = buffer.system_timestamp_to_elapsed_ms(hotkey_timestamp_100ns) else {
            tracing::warn!("The hotkey was pressed before this recording started");
            return Err("BUFFER WARMING UP");
        };
        buffer.keep_from(Some(pressed_ms.saturating_sub(current.duration_ms)));
        (pressed_ms, buffer.timeline_generation())
    };
    let _kept = KeptReplay(buffer);

    // The newest video is still inside the encoder. The clip has to end when the
    // key was pressed, not where the stored video happens to end.
    publish_status(weak_ui, "FINALIZING REPLAY...", false);
    let waiting = Instant::now();
    wait_for_video(state, buffer, generation, pressed_ms).inspect_err(|status| {
        tracing::warn!(
            status,
            waited_ms = waiting.elapsed().as_millis() as u64,
            "The video of the last moment did not arrive in time"
        );
    })?;

    let (snapshot, origin_100ns) = {
        // Capture must not be replaced between this check and the selection.
        // It only locks the buffer, so this order cannot deadlock.
        let active = state.lock();
        if !active.records_to(buffer) {
            return Err("CAPTURE UNAVAILABLE");
        }
        let video = buffer.lock();
        if video.timeline_generation() != generation {
            return Err("CAPTURE RECOVERING");
        }
        let previous_end_ms = progress
            .cursor
            .as_ref()
            .filter(|cursor| {
                cursor.timeline_generation == generation
                    && std::ptr::eq(cursor.buffer.as_ptr(), Arc::as_ptr(buffer))
            })
            .map(|cursor| cursor.end_ms);
        let snapshot = select_clip(&video, pressed_ms, current.duration_ms, previous_end_ms)?;
        let origin_100ns = video.timeline_origin_100ns().ok_or("CAPTURE CLOCK ERROR")?;
        (snapshot, origin_100ns)
    };

    let audio_range = [snapshot.requested_start_ms, snapshot.requested_end_ms]
        .map(|elapsed_ms| origin_100ns + (elapsed_ms * 10_000) as i64);
    let end_ms = snapshot.requested_end_ms;
    let job = SaveJob {
        system_audio: select_audio(&current.system_audio_buffer, "PC AUDIO", audio_range),
        microphone_audio: select_audio(&current.microphone_audio_buffer, "MICROPHONE", audio_range),
        snapshot,
        system_audio_volume_percent: current.system_audio_volume_percent,
        microphone_volume_percent: current.microphone_volume_percent,
        output_path: next_output_path(&current.save_directory, clip_time),
    };
    match sender.try_send(job) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            tracing::warn!("Too many clips are being saved; the hotkey was ignored");
            return Err("SAVE QUEUE FULL");
        }
        Err(TrySendError::Disconnected(_)) => {
            tracing::error!("The save thread is not running");
            return Err("SAVE UNAVAILABLE");
        }
    }
    progress
        .cooldown
        .record_successful_enqueue_at(Instant::now());
    progress.cursor = Some(ReplayCursor {
        buffer: Arc::downgrade(buffer),
        timeline_generation: generation,
        end_ms,
    });
    publish_status(weak_ui, "SAVING REPLAY...", false);
    Ok(())
}

/// Lets the replay go on dropping old video when the clip has what it needs.
struct KeptReplay<'a>(&'a Mutex<CircularBuffer>);

impl Drop for KeptReplay<'_> {
    fn drop(&mut self) {
        self.0.lock().keep_from(None);
    }
}

/// Waits until the buffer holds the video of `end_ms`.
fn wait_for_video(
    state: &SharedReplaySaveState,
    buffer: &Arc<Mutex<CircularBuffer>>,
    generation: u64,
    end_ms: u64,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + GOP_FINALIZATION_TIMEOUT;
    loop {
        if !state.lock().records_to(buffer) {
            return Err("CAPTURE UNAVAILABLE");
        }
        {
            let buffer = buffer.lock();
            if buffer.timeline_generation() != generation {
                return Err("CAPTURE RECOVERING");
            }
            if buffer
                .latest_end_ms()
                .is_some_and(|latest| latest >= end_ms)
            {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err("CAPTURE LAGGING");
        }
        thread::sleep(GOP_FINALIZATION_POLL_INTERVAL);
    }
}

/// Takes the last `duration_ms`, or less if there is less, never repeating what
/// the previous clip already has.
fn select_clip(
    video: &CircularBuffer,
    pressed_ms: u64,
    duration_ms: u64,
    previous_end_ms: Option<u64>,
) -> Result<BufferSnapshot, &'static str> {
    let available_start_ms = video.continuous_start_ms().unwrap_or(pressed_ms);
    if previous_end_ms.is_none()
        && pressed_ms.saturating_sub(available_start_ms) < MINIMUM_FIRST_CLIP_MS
    {
        tracing::warn!("There is nothing recorded yet");
        return Err("BUFFER WARMING UP");
    }
    let Some((start_ms, end_ms)) =
        requested_clip_range(pressed_ms, duration_ms, previous_end_ms, available_start_ms)
    else {
        tracing::info!("There is nothing new since the previous clip");
        return Err("NO NEW FOOTAGE");
    };
    let snapshot = video.snapshot_range(start_ms, end_ms).map_err(|error| {
        tracing::warn!(%error, "Could not select the clip");
        "BUFFER WARMING UP"
    })?;
    if let Some(gap_ms) = snapshot.first_uncovered_interval_ms() {
        tracing::warn!(?gap_ms, "The replay has a gap; the clip was not saved");
        return Err("BUFFER WARMING UP");
    }
    tracing::info!(start_ms, end_ms, ?previous_end_ms, "Clip selected");
    Ok(snapshot)
}

fn select_audio(
    buffer: &Option<Arc<Mutex<AudioBuffer>>>,
    source: &str,
    [start_100ns, end_100ns]: [i64; 2],
) -> Option<AudioSnapshot> {
    let audio = buffer
        .as_ref()?
        .lock()
        .snapshot_range(start_100ns, end_100ns);
    audio
        .inspect_err(|error| tracing::warn!(source, %error, "The clip will not have this sound"))
        .ok()
}
/// Computes a replay interval without overlapping the previously accepted
/// clip. The configured duration is a maximum: the interval never starts before
/// the previous clip ended or before the continuous footage in the buffer.
fn requested_clip_range(
    end_ms: u64,
    duration_ms: u64,
    previous_end_ms: Option<u64>,
    available_start_ms: u64,
) -> Option<(u64, u64)> {
    let start_ms = end_ms
        .saturating_sub(duration_ms)
        .max(previous_end_ms.unwrap_or(0))
        .max(available_start_ms);
    (start_ms < end_ms).then_some((start_ms, end_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mft_encoder::{EncoderEvent, EncoderSelection, RawFrame, VideoEncoder};
    use clipzy_core::{AudioChunk, BufferLimits};

    const FRAME_100NS: i64 = 166_667;

    /// Adds `seconds` of video from a new encoder.
    fn record(
        buffer: &mut CircularBuffer,
        (width, height): (u32, u32),
        start_ms: i64,
        seconds: i64,
    ) {
        let selection = EncoderSelection::SoftwareOnly;
        let mut encoder =
            VideoEncoder::start_with_selection(width, height, 60, 4_000_000, 1, selection).unwrap();
        for index in 0..seconds * 60 {
            let frame = || RawFrame {
                timestamp_100ns: start_ms * 10_000 + index * FRAME_100NS,
                duration_100ns: FRAME_100NS,
                width,
                height,
                row_pitch: width * 4,
                bgra: Arc::new(vec![index as u8; (width * height * 4) as usize]),
                nv12: None,
            };
            while !encoder.submit(frame()).unwrap() {
                thread::sleep(Duration::from_millis(1));
            }
        }
        buffer.start_recording();
        for event in encoder.stop_and_drain().unwrap() {
            if let EncoderEvent::Gop {
                start_ms,
                duration_ms,
                payload,
            } = event
            {
                buffer
                    .push_segment(start_ms, duration_ms, true, payload)
                    .unwrap();
            }
        }
    }

    #[test]
    #[ignore = "needs the Windows software H.264 encoder"]
    fn a_new_video_size_splits_the_clip_and_nothing_else_does() {
        let mut buffer = CircularBuffer::new(BufferLimits {
            retention_ms: 60_000,
            memory_bytes: 64 * 1024 * 1024,
            disk_bytes: 64 * 1024 * 1024,
        })
        .unwrap();
        record(&mut buffer, (1_280, 720), 0, 2);
        record(&mut buffer, (1_280, 720), 4_000, 2);
        record(&mut buffer, (854, 480), 7_000, 2);

        let origin_100ns = 50_000_000;
        let sound = (0..90)
            .map(|index| AudioChunk::new(origin_100ns + index * 1_000_000, vec![0.1; 9_600]))
            .collect::<Result<_, _>>()
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let job = |start_ms: u64, end_ms: u64| {
            let at = |ms: u64| origin_100ns + (ms * 10_000) as i64;
            let sound = AudioSnapshot {
                requested_start_100ns: at(0),
                requested_end_100ns: at(9_000),
                timeline_generation: 0,
                chunks: Vec::clone(&sound),
            };
            SaveJob {
                snapshot: buffer.snapshot_range(start_ms, end_ms).unwrap(),
                system_audio: sound.part(at(start_ms), at(end_ms)),
                microphone_audio: None,
                system_audio_volume_percent: 100,
                microphone_volume_percent: 100,
                output_path: folder.path().join("clip.mp4"),
            }
        };
        let save = |job: SaveJob| -> Vec<(String, u64, bool)> {
            job.split_by_format()
                .into_iter()
                .map(|part| {
                    let (report, _) = part.save(None).unwrap();
                    println!("{report:?}");
                    let name = report.output_path.file_name().unwrap();
                    let name = name.to_string_lossy().into_owned();
                    (name, report.duration_ms, report.audio_samples > 0)
                })
                .collect()
        };

        // The interruption between the first two stays inside one clip.
        assert_eq!(
            save(job(500, 5_900)),
            [("clip.mp4".to_owned(), 5_400, true)]
        );
        assert_eq!(
            save(job(500, 8_500)),
            [
                ("clip (001).mp4".to_owned(), 6_500, true),
                ("clip (002).mp4".to_owned(), 1_500, true),
            ]
        );
        // Half a second of the other monitor is not worth a file.
        assert_eq!(
            save(job(500, 7_500)),
            [("clip (003).mp4".to_owned(), 6_500, true)]
        );
    }

    #[test]
    fn first_clip_uses_the_full_configured_replay_window() {
        assert_eq!(
            requested_clip_range(60_000, 30_000, None, 23_000),
            Some((30_000, 60_000))
        );
    }

    #[test]
    fn first_clip_is_shorter_while_the_buffer_is_still_filling() {
        assert_eq!(
            requested_clip_range(12_000, 30_000, None, 0),
            Some((0, 12_000))
        );
        // After an interruption only the footage since then is continuous.
        assert_eq!(
            requested_clip_range(60_000, 30_000, Some(20_000), 48_000),
            Some((48_000, 60_000))
        );
        assert_eq!(requested_clip_range(500, 30_000, None, 500), None);
    }

    #[test]
    fn the_next_clip_starts_where_the_last_one_ended() {
        assert_eq!(
            requested_clip_range(36_000, 30_000, Some(30_000), 0),
            Some((30_000, 36_000))
        );
    }

    #[test]
    fn the_next_clip_respects_the_chosen_duration() {
        assert_eq!(
            requested_clip_range(80_000, 30_000, Some(30_000), 43_000),
            Some((50_000, 80_000))
        );
    }

    #[test]
    fn no_new_closed_gop_produces_no_replay_range() {
        assert_eq!(requested_clip_range(30_000, 30_000, Some(30_000), 0), None);
        assert_eq!(requested_clip_range(29_000, 30_000, Some(30_000), 0), None);
    }

    #[test]
    fn clip_filename_uses_local_date_and_time_components() {
        assert_eq!(
            clip_filename_stem(ClipTimestamp {
                year: 2026,
                month: 11,
                day: 24,
                hour: 15,
                minute: 42,
                second: 8,
            }),
            "clipzy 2026.11.24 - 15.42.08"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClipTimestamp {
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
}

fn current_local_clip_timestamp() -> ClipTimestamp {
    let local_time: SYSTEMTIME = unsafe { GetLocalTime() };
    ClipTimestamp {
        year: local_time.wYear,
        month: local_time.wMonth,
        day: local_time.wDay,
        hour: local_time.wHour,
        minute: local_time.wMinute,
        second: local_time.wSecond,
    }
}

fn clip_filename_stem(timestamp: ClipTimestamp) -> String {
    format!(
        "clipzy {:04}.{:02}.{:02} - {:02}.{:02}.{:02}",
        timestamp.year,
        timestamp.month,
        timestamp.day,
        timestamp.hour,
        timestamp.minute,
        timestamp.second
    )
}

fn next_output_path(directory: &std::path::Path, timestamp: ClipTimestamp) -> PathBuf {
    unused_clip_path(directory, &clip_filename_stem(timestamp))
}

pub(crate) fn publish_status(
    weak_ui: &slint::Weak<AppWindow>,
    status: &'static str,
    restore: bool,
) {
    let sequence = STATUS_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
    let log_status = status;
    let weak_ui = weak_ui.clone();
    let result = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak_ui.upgrade() else {
            tracing::warn!(
                status = log_status,
                "Could not update replay status because the UI no longer exists"
            );
            return;
        };
        ui.set_settings_status(status.into());
        if restore {
            let weak_ui = ui.as_weak();
            let expected_status = status.to_owned();
            slint::Timer::single_shot(Duration::from_secs(3), move || {
                if STATUS_SEQUENCE.load(Ordering::Acquire) == sequence
                    && let Some(ui) = weak_ui.upgrade()
                    && ui.get_settings_status().as_str() == expected_status.as_str()
                {
                    let next_status = if ui.get_pending_changes() {
                        "PENDING CHANGES"
                    } else {
                        "SETTINGS UP TO DATE"
                    };
                    ui.set_settings_status(next_status.into());
                }
            });
        }
    });
    if let Err(error) = result {
        tracing::error!(status, %error, "Could not schedule replay status update on the Slint event loop");
    }
}
