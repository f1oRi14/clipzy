//! Keeps a capture session alive.
//!
//! A supervisor thread starts the session, repeats frames while the screen is
//! still, and starts a new session after an error, a monitor change or sleep.
//! Only sleep and choosing another monitor empty the replay.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    },
    time::{Duration, Instant},
};

use clipzy_core::{AudioBuffer, BufferLimits, CircularBuffer};
use parking_lot::Mutex;
use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_NOREMOVE, PeekMessageW};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiError, GraphicsCaptureApiHandler},
    d3d11::D3dDeviceType,
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
};

use super::{
    CaptureFlags, CaptureOptions, CaptureStats, RollingBufferCapture,
    border::{capture_border_can_be_hidden, yellow_border_fix},
    gpu_surface_capture_preferred, panic_payload_message,
    source::DuplicatedFrame,
};
use crate::{
    audio_capture::AudioRuntime,
    audio_devices::{AudioDevice, AudioSource, ChosenDevices},
    monitors,
    screen_duplication::ScreenDuplication,
    thread_priority::{RealtimeTask, RealtimeThread},
};

// Windows 11 24H2+ can leave WGC's default minimum update interval at roughly
// 16 ms. On a 144 Hz display this can reduce delivered frames to ~48 FPS. Ask
// for a short OS-side interval, then pace frames locally to the configured FPS.
const WGC_MIN_UPDATE_INTERVAL: Duration = Duration::from_millis(1);
/// How often the supervisor checks the live session. The same wake-up lets a
/// session with a static screen repeat its last frame (see `idle_tick`).
const CAPTURE_SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// A monitor change is over when Windows has not mentioned it for this long.
const DISPLAY_SETTLE_TIME: Duration = Duration::from_millis(200);
const CAPTURE_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const CAPTURE_RETRY_MAX_DELAY: Duration = Duration::from_secs(15);
const CAPTURE_STABLE_SESSION_RESET: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub enum CaptureEngineEvent {
    FirstFrame,
    Recovering,
    /// The device that a source records now, if there is one.
    AudioDevice(AudioSource, Option<AudioDevice>),
}

type CaptureEventCallback = Arc<Mutex<Box<dyn Fn(CaptureEngineEvent) + Send + 'static>>>;

fn notify_capture_event(callback: &CaptureEventCallback, event: CaptureEngineEvent) {
    let callback = callback.lock();
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event))).is_err() {
        tracing::error!("A capture status callback panicked");
    }
}

/// How the screen is read. Unset means automatic; `duplication` or `wgc` force
/// one method for testing.
pub(super) const CAPTURE_METHOD_ENV: &str = "CLIPZY_CAPTURE_METHOD";

/// Desktop Duplication sessions that failed soon after starting, in a row.
static DUPLICATION_FAILURES: AtomicU32 = AtomicU32::new(0);

/// After this many, a border is better than a replay that keeps restarting.
const DUPLICATION_FAILURE_LIMIT: u32 = 3;

/// Failures in a row after a session that ran for `lasted` ended with an error.
fn duplication_failures_after(previous: u32, lasted: Duration) -> u32 {
    if lasted < CAPTURE_STABLE_SESSION_RESET {
        previous.saturating_add(1)
    } else {
        0
    }
}

/// Desktop Duplication replaces Windows Graphics Capture only where Windows
/// shows the capture border, and only while it works.
fn prefer_screen_duplication(
    forced: Option<&str>,
    border_is_hidden: bool,
    recent_failures: u32,
) -> bool {
    match forced
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("duplication") => true,
        Some("wgc") => false,
        _ => !border_is_hidden && recent_failures < DUPLICATION_FAILURE_LIMIT,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePowerEvent {
    Suspend,
    Resume,
    DisplayChanged,
    /// The user chose another monitor. The replay starts again, so that no clip
    /// mixes both.
    MonitorChosen,
    /// Windows started allowing borderless capture while clipzy was running.
    /// The border is fixed when a WGC session starts, so it must be replaced.
    BorderAllowed,
    /// The user turned the yellow border fix on or off.
    BorderFixChanged,
}

enum CaptureSupervisorCommand {
    Stop,
    Power(CapturePowerEvent),
}

/// Owns the capture supervisor and shared rolling replay buffer.
///
/// The supervisor owns each `CaptureControl`, observes the underlying WGC
/// thread through `is_finished`/`wait`, and starts a fresh session after an
/// unexpected close or error. The shared buffer identity remains stable so the
/// replay-save hotkey can continue using the same `Arc<Mutex<CircularBuffer>>`.
pub struct WindowsCaptureEngine {
    stop_sender: Option<Sender<CaptureSupervisorCommand>>,
    supervisor: Option<std::thread::JoinHandle<()>>,
    buffer: Arc<Mutex<CircularBuffer>>,
    audio_runtime: AudioRuntime,
}

impl WindowsCaptureEngine {
    /// Starts a supervised WGC session preferring the asynchronous hardware
    /// H.264 encoder. Unexpected WGC termination is retried with backoff.
    pub fn start(
        on_event: impl Fn(CaptureEngineEvent) + Send + 'static,
        options: CaptureOptions,
        audio_devices: &ChosenDevices,
    ) -> Result<Self, String> {
        let buffer = Arc::new(Mutex::new(
            CircularBuffer::new(BufferLimits {
                retention_ms: options.retention_ms,
                memory_bytes: options.memory_budget_bytes,
                disk_bytes: options.disk_budget_bytes,
            })
            .map_err(|error| format!("Could not initialize replay buffer: {error}"))?,
        ));
        let on_event: CaptureEventCallback = Arc::new(Mutex::new(Box::new(on_event)));
        let device_callback = Arc::clone(&on_event);
        let audio_runtime = AudioRuntime::start(
            options.audio_retention_ms(),
            audio_devices,
            move |source, device| {
                notify_capture_event(
                    &device_callback,
                    CaptureEngineEvent::AudioDevice(source, device),
                );
            },
        )
        .map_err(|error| format!("Could not initialize audio runtime: {error}"))?;
        let audio_system_buffer = audio_runtime.system_buffer();
        let audio_microphone_buffer = audio_runtime.microphone_buffer();
        let (stop_sender, stop_receiver) = mpsc::channel();
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let supervisor_buffer = Arc::clone(&buffer);

        let supervisor = std::thread::Builder::new()
            .name("clipzy-capture-supervisor".to_owned())
            .spawn(move || {
                Supervisor {
                    commands: stop_receiver,
                    buffer: supervisor_buffer,
                    audio_buffers: [audio_system_buffer, audio_microphone_buffer],
                    options,
                    on_event,
                }
                .run(ready_sender);
            })
            .map_err(|error| format!("Could not create the capture supervisor: {error}"))?;

        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_sender: Some(stop_sender),
                supervisor: Some(supervisor),
                buffer,
                audio_runtime,
            }),
            Ok(Err(error)) => {
                let _ = stop_sender.send(CaptureSupervisorCommand::Stop);
                if supervisor.join().is_err() {
                    tracing::error!("The capture thread panicked");
                }
                Err(error)
            }
            Err(error) => {
                let _ = stop_sender.send(CaptureSupervisorCommand::Stop);
                if supervisor.join().is_err() {
                    tracing::error!("The capture thread panicked while starting");
                }
                Err(format!(
                    "Capture supervisor stopped during startup: {error}"
                ))
            }
        }
    }

    pub fn shared_buffer(&self) -> Arc<Mutex<CircularBuffer>> {
        Arc::clone(&self.buffer)
    }

    /// PC audio and microphone.
    pub fn shared_audio_buffers(&self) -> (Arc<Mutex<AudioBuffer>>, Arc<Mutex<AudioBuffer>>) {
        (
            self.audio_runtime.system_buffer(),
            self.audio_runtime.microphone_buffer(),
        )
    }

    pub fn power_event_sender(&self) -> Sender<CapturePowerEvent> {
        let sender = self
            .stop_sender
            .as_ref()
            .expect("live capture engine has a supervisor sender")
            .clone();
        let (power_sender, power_receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipzy-power-forwarder".to_owned())
            .spawn(move || {
                while let Ok(event) = power_receiver.recv() {
                    if sender.send(CaptureSupervisorCommand::Power(event)).is_err() {
                        break;
                    }
                }
            })
            .expect("could not create power-event forwarding thread");
        power_sender
    }
}

impl Drop for WindowsCaptureEngine {
    fn drop(&mut self) {
        if let Some(sender) = self.stop_sender.take() {
            let _ = sender.send(CaptureSupervisorCommand::Stop);
        }
        if let Some(supervisor) = self.supervisor.take() {
            let shutdown_started = Instant::now();
            if supervisor.join().is_err() {
                tracing::error!("The capture thread panicked while stopping");
            }
            tracing::info!(
                elapsed_ms = shutdown_started.elapsed().as_millis() as u64,
                "Capture stopped"
            );
        }
    }
}

fn start_capture_session(
    buffer: Arc<Mutex<CircularBuffer>>,
    options: CaptureOptions,
    on_event: &CaptureEventCallback,
) -> Result<CaptureControl<RollingBufferCapture, String>, String> {
    let monitor = monitors::recorded().ok_or("Windows reports no monitor")?;
    let monitor = Monitor::from_raw_hmonitor(monitor.handle().0);
    let width = monitor
        .width()
        .map_err(|error| format!("Could not read the monitor width: {error}"))?
        & !1;
    let height = monitor
        .height()
        .map_err(|error| format!("Could not read the monitor height: {error}"))?
        & !1;
    let display_name = monitor.name().unwrap_or_else(|_| "Monitor".to_owned());
    let adapter_name = monitor
        .device_string()
        .unwrap_or_else(|_| "Unknown display adapter".to_owned());
    tracing::info!(
        display = %display_name,
        adapter = %adapter_name,
        width,
        height,
        fps = options.frame_rate,
        estimated_bitrate = options.bitrate,
        retention_ms = options.retention_ms,
        "Starting capture"
    );

    let prefer_gpu_surface = gpu_surface_capture_preferred();
    let make_flags = || {
        let first_frame_callback = Arc::clone(on_event);
        CaptureFlags {
            stats: Arc::new(CaptureStats::new(move || {
                notify_capture_event(&first_frame_callback, CaptureEngineEvent::FirstFrame);
            })),
            width,
            height,
            options,
            prefer_gpu_surface,
            buffer: Arc::clone(&buffer),
        }
    };
    let forced_method = std::env::var(CAPTURE_METHOD_ENV).ok();
    if prefer_screen_duplication(
        forced_method.as_deref(),
        capture_border_can_be_hidden() && !yellow_border_fix(),
        DUPLICATION_FAILURES.load(Ordering::Relaxed),
    ) {
        match start_screen_duplication(monitor, make_flags()) {
            Ok(control) => {
                tracing::info!("Capturing with Desktop Duplication");
                return Ok(control);
            }
            Err(error) => tracing::warn!(
                %error,
                "Desktop Duplication is unavailable; the capture border will show"
            ),
        }
    }
    let flags = make_flags();
    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::Default,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Custom(WGC_MIN_UPDATE_INTERVAL),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    );
    let control = RollingBufferCapture::start_free_threaded(settings)
        .map_err(|error| format!("Could not start Windows Graphics Capture: {error}"))?;
    Ok(control)
}

type ScreenCaptureError = GraphicsCaptureApiError<String>;

/// Starts a Desktop Duplication session that feeds the same handler, and is
/// controlled the same way, as a Windows Graphics Capture session.
fn start_screen_duplication(
    monitor: Monitor,
    flags: CaptureFlags,
) -> Result<CaptureControl<RollingBufferCapture, String>, String> {
    let halt = Arc::new(AtomicBool::new(false));
    let thread_halt = Arc::clone(&halt);
    let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("clipzy-screen-duplication".to_owned())
        .spawn(move || -> Result<(), ScreenCaptureError> {
            // `CaptureControl::stop` posts a message, so the thread needs a
            // message queue; this call creates it.
            let mut message = MSG::default();
            // SAFETY: the output outlives the call.
            let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
            // Images are replaced when this thread wakes up late.
            let _priority = RealtimeThread::enter(RealtimeTask::Capture);

            let opened = ScreenDuplication::open(monitor.as_raw_hmonitor()).and_then(|screen| {
                let handler = RollingBufferCapture::new(Context {
                    flags,
                    device: screen.device().clone(),
                    device_type: D3dDeviceType::Hardware,
                    device_context: screen.context().clone(),
                })?;
                Ok((screen, handler))
            });
            let (mut screen, handler) = match opened {
                Ok((screen, handler)) => (screen, Arc::new(parking_lot::Mutex::new(handler))),
                Err(error) => {
                    let _ = ready_sender.send(Err(error));
                    return Ok(());
                }
            };
            if ready_sender.send(Ok(Arc::clone(&handler))).is_err() {
                return Ok(());
            }
            let started = Instant::now();
            run_screen_duplication(&mut screen, &handler, &thread_halt).map_err(|error| {
                // Games change the resolution all the time: that is not a failure.
                if screen.outgrown() {
                    handler.lock().screen_outgrew_session = true;
                } else {
                    let previous = DUPLICATION_FAILURES.load(Ordering::Relaxed);
                    DUPLICATION_FAILURES.store(
                        duplication_failures_after(previous, started.elapsed()),
                        Ordering::Relaxed,
                    );
                }
                ScreenCaptureError::FrameHandlerError(error)
            })
        })
        .map_err(|error| format!("Could not create the screen capture thread: {error}"))?;
    let handler = ready_receiver
        .recv()
        .map_err(|_| "The screen capture thread ended while starting".to_owned())??;
    Ok(CaptureControl::new(thread, halt, handler))
}

fn run_screen_duplication(
    screen: &mut ScreenDuplication,
    handler: &parking_lot::Mutex<RollingBufferCapture>,
    halt: &AtomicBool,
) -> Result<(), String> {
    while !halt.load(Ordering::Relaxed) {
        #[cfg(test)]
        if tests::OUTGROW_SCREEN.swap(false, Ordering::Relaxed) {
            screen.outgrow_for_test();
        }
        let Some(timestamp_100ns) = screen.next_frame()? else {
            continue;
        };
        let kept = {
            let mut handler = handler.lock();
            let kept_before = handler.paced_frames_accepted;
            handler.handle_screen_frame(&DuplicatedFrame {
                screen,
                timestamp_100ns,
            })?;
            handler.paced_frames_accepted > kept_before
        };
        screen.frame_handled(kept)?;
    }
    Ok(())
}

fn capture_retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    let multiplier = 1_u32 << shift;
    CAPTURE_RETRY_BASE_DELAY
        .saturating_mul(multiplier)
        .min(CAPTURE_RETRY_MAX_DELAY)
}

/// Lets a session with a static screen repeat its last frame. `try_lock` keeps
/// this from ever delaying a WGC callback: if the handler is busy a frame is
/// arriving and the screen is not static.
fn run_idle_repeat_tick(control: &CaptureControl<RollingBufferCapture, String>) {
    let callback = control.callback();
    let Some(mut handler) = callback.try_lock() else {
        return;
    };
    if let Err(error) = handler.idle_tick(Instant::now()) {
        handler.idle.disabled = true;
        tracing::warn!(
            %error,
            "Could not repeat the last image; a still screen will not be recorded"
        );
    }
}

type CaptureSession = CaptureControl<RollingBufferCapture, String>;

enum SessionEnd {
    Stop,
    Sleep,
    OtherMonitor,
    Restart(&'static str),
    Failed,
}

struct Supervisor {
    commands: Receiver<CaptureSupervisorCommand>,
    buffer: Arc<Mutex<CircularBuffer>>,
    audio_buffers: [Arc<Mutex<AudioBuffer>>; 2],
    options: CaptureOptions,
    on_event: CaptureEventCallback,
}

/// The functions that return `bool` tell whether to continue. `false` means that
/// clipzy is closing.
impl Supervisor {
    fn run(self, ready: SyncSender<Result<(), String>>) {
        let mut ready = Some(ready);
        let mut attempt = 0;
        loop {
            let session = match self.start_session() {
                Ok(session) => session,
                Err(error) => {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Err(error));
                        return;
                    }
                    attempt += 1;
                    if !self.wait_before_retry(attempt, &error) {
                        return;
                    }
                    continue;
                }
            };
            if let Some(ready) = ready.take() {
                let _ = ready.send(Ok(()));
            }

            let started_at = Instant::now();
            match self.watch(&session) {
                SessionEnd::Stop => {
                    stop_session(session);
                    return;
                }
                SessionEnd::Restart(reason) => {
                    tracing::info!(reason, "Restarting capture");
                    let capture = session.callback();
                    stop_session(session);
                    store_last_images(&capture);
                    self.report_interruption();
                    if !self.wait_for_changes_to_settle() {
                        return;
                    }
                    attempt = 0;
                }
                SessionEnd::OtherMonitor => {
                    tracing::info!("Recording the chosen monitor");
                    stop_session(session);
                    self.report_interruption();
                    self.empty_replay();
                    if !self.wait_for_changes_to_settle() {
                        return;
                    }
                    attempt = 0;
                }
                SessionEnd::Sleep => {
                    tracing::info!("Windows is going to sleep; stopping capture");
                    stop_session(session);
                    self.report_interruption();
                    if !self.wait_for_resume() {
                        return;
                    }
                    tracing::info!("Windows is awake; starting capture again");
                    attempt = 0;
                }
                SessionEnd::Failed => {
                    let capture = session.callback();
                    let reason = match session.wait() {
                        Ok(()) => "Windows closed the capture session".to_owned(),
                        Err(error) => error.to_string(),
                    };
                    store_last_images(&capture);
                    if capture.lock().screen_outgrew_session {
                        tracing::info!(reason, "Restarting capture");
                        self.report_interruption();
                        if !self.wait_for_changes_to_settle() {
                            return;
                        }
                        attempt = 0;
                        continue;
                    }
                    if started_at.elapsed() >= CAPTURE_STABLE_SESSION_RESET {
                        attempt = 0;
                    }
                    attempt += 1;
                    if !self.wait_before_retry(attempt, &reason) {
                        return;
                    }
                }
            }
        }
    }

    fn start_session(&self) -> Result<CaptureSession, String> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            start_capture_session(Arc::clone(&self.buffer), self.options, &self.on_event)
        }))
        .unwrap_or_else(|payload| {
            Err(format!(
                "Starting capture panicked: {}",
                panic_payload_message(payload.as_ref())
            ))
        })
    }

    /// Repeats images while the screen is still, until the session has to end.
    fn watch(&self, session: &CaptureSession) -> SessionEnd {
        loop {
            if session.is_finished() {
                return SessionEnd::Failed;
            }
            run_idle_repeat_tick(session);
            match self.commands.recv_timeout(CAPTURE_SUPERVISOR_POLL_INTERVAL) {
                Ok(CaptureSupervisorCommand::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    return SessionEnd::Stop;
                }
                Ok(CaptureSupervisorCommand::Power(event)) => match event {
                    CapturePowerEvent::Suspend => return SessionEnd::Sleep,
                    CapturePowerEvent::Resume => {}
                    CapturePowerEvent::DisplayChanged => {
                        return SessionEnd::Restart("the monitor changed");
                    }
                    CapturePowerEvent::MonitorChosen => return SessionEnd::OtherMonitor,
                    CapturePowerEvent::BorderAllowed => {
                        return SessionEnd::Restart("the capture border can be hidden");
                    }
                    CapturePowerEvent::BorderFixChanged => {
                        DUPLICATION_FAILURES.store(0, Ordering::Relaxed);
                        return SessionEnd::Restart("the yellow border fix changed");
                    }
                },
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn report_interruption(&self) {
        notify_capture_event(&self.on_event, CaptureEngineEvent::Recovering);
    }

    /// Windows sends several notifications for one change.
    fn wait_for_changes_to_settle(&self) -> bool {
        loop {
            match self.commands.recv_timeout(DISPLAY_SETTLE_TIME) {
                Ok(CaptureSupervisorCommand::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    return false;
                }
                Ok(CaptureSupervisorCommand::Power(CapturePowerEvent::Suspend)) => {
                    return self.wait_for_resume();
                }
                Ok(CaptureSupervisorCommand::Power(CapturePowerEvent::MonitorChosen)) => {
                    self.empty_replay();
                }
                Ok(CaptureSupervisorCommand::Power(_)) => {}
                Err(RecvTimeoutError::Timeout) => return true,
            }
        }
    }

    fn wait_for_resume(&self) -> bool {
        loop {
            match self.commands.recv() {
                Ok(CaptureSupervisorCommand::Stop) | Err(_) => return false,
                Ok(CaptureSupervisorCommand::Power(CapturePowerEvent::Resume)) => break,
                Ok(CaptureSupervisorCommand::Power(_)) => {}
            }
        }
        self.empty_replay();
        true
    }

    fn empty_replay(&self) {
        self.buffer.lock().clear();
        for audio in &self.audio_buffers {
            audio.lock().clear();
        }
    }

    fn wait_before_retry(&self, attempt: u32, reason: &str) -> bool {
        let delay = capture_retry_delay(attempt);
        tracing::warn!(
            attempt,
            retry_after_ms = delay.as_millis() as u64,
            reason,
            "Capture is not running; trying again"
        );
        self.report_interruption();
        match self.commands.recv_timeout(delay) {
            Ok(CaptureSupervisorCommand::Stop) | Err(RecvTimeoutError::Disconnected) => false,
            Ok(CaptureSupervisorCommand::Power(CapturePowerEvent::Suspend)) => {
                self.wait_for_resume()
            }
            Ok(CaptureSupervisorCommand::Power(CapturePowerEvent::MonitorChosen)) => {
                self.empty_replay();
                true
            }
            Ok(CaptureSupervisorCommand::Power(_)) | Err(RecvTimeoutError::Timeout) => true,
        }
    }
}

fn stop_session(session: CaptureSession) {
    let started = Instant::now();
    let result = session.stop();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(()) => tracing::info!(elapsed_ms, "Capture session stopped"),
        Err(error) => {
            tracing::warn!(%error, elapsed_ms, "The capture session ended with an error");
        }
    }
}

/// The encoder still holds the last seconds. Without them a clip would show a
/// still image for longer than the interruption lasted.
fn store_last_images(capture: &Mutex<RollingBufferCapture>) {
    if let Err(error) = capture.lock().on_closed() {
        tracing::warn!(%error, "The last images before the interruption may be missing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::GPU_SURFACE_ROUTE_OVERRIDE_ENV;
    use clipzy_core::AppConfig;

    /// Makes the next image of Desktop Duplication arrive in a larger size.
    pub(super) static OUTGROW_SCREEN: AtomicBool = AtomicBool::new(false);

    #[test]
    fn duplication_is_used_only_where_the_border_cannot_be_hidden() {
        use super::prefer_screen_duplication;
        assert!(prefer_screen_duplication(None, false, 0));
        assert!(!prefer_screen_duplication(None, true, 0));
        assert!(prefer_screen_duplication(Some(" Duplication "), true, 9));
        assert!(!prefer_screen_duplication(Some("wgc"), false, 0));
        assert!(!prefer_screen_duplication(Some("other"), true, 0));
    }

    #[test]
    fn duplication_is_given_up_after_failing_repeatedly() {
        use super::{duplication_failures_after, prefer_screen_duplication};
        use std::time::Duration;

        let mut failures = 0;
        for expected in [true, true, false] {
            failures = duplication_failures_after(failures, Duration::from_secs(2));
            assert_eq!(prefer_screen_duplication(None, false, failures), expected);
        }
        // A session that had worked for a while starts the count again.
        assert_eq!(duplication_failures_after(2, Duration::from_secs(600)), 0);
    }

    #[test]
    fn capture_retry_backoff_grows_and_is_capped() {
        assert_eq!(capture_retry_delay(1), Duration::from_secs(1));
        assert_eq!(capture_retry_delay(2), Duration::from_secs(2));
        assert_eq!(capture_retry_delay(3), Duration::from_secs(4));
        assert_eq!(capture_retry_delay(4), Duration::from_secs(8));
        assert_eq!(capture_retry_delay(5), CAPTURE_RETRY_MAX_DELAY);
        assert_eq!(capture_retry_delay(10), CAPTURE_RETRY_MAX_DELAY);
    }

    #[test]
    fn capture_retry_attempt_zero_uses_initial_delay() {
        assert_eq!(capture_retry_delay(0), Duration::from_secs(1));
    }

    /// Records the real screen without a border through both encoder inputs and
    /// saves a clip from the replay:
    /// `cargo test -p clipzy duplication_feeds -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "needs an active monitor and an H.264 encoder"]
    fn duplication_feeds_the_whole_replay_engine() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(std::io::stdout)
            .try_init();
        // clipzy's window keeps the Windows Runtime loaded between sessions.
        // SAFETY: balanced only by the end of the process.
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }.unwrap();
        let directory = tempfile::tempdir().unwrap();
        for (method, gpu_surface) in [
            ("wgc", "1"),
            ("duplication", "1"),
            ("wgc", "0"),
            ("duplication", "0"),
        ] {
            // Lets a script measure one route at a time.
            if std::env::var("CLIPZY_TEST_ROUTE")
                .is_ok_and(|route| route != format!("{method}{gpu_surface}"))
            {
                continue;
            }
            // SAFETY: this test runs alone and sets the variables before the
            // engine creates its threads.
            unsafe {
                std::env::set_var(CAPTURE_METHOD_ENV, method);
                std::env::set_var(GPU_SURFACE_ROUTE_OVERRIDE_ENV, gpu_surface);
            }
            let mut options = CaptureOptions::from_config(&AppConfig::default());
            if let Some(height) = std::env::var("CLIPZY_TEST_HEIGHT")
                .ok()
                .and_then(|height| height.parse().ok())
            {
                options.target_height = height;
            }
            let engine =
                WindowsCaptureEngine::start(|_| {}, options, &ChosenDevices::default()).unwrap();
            std::thread::sleep(Duration::from_secs(11));
            let snapshot = {
                let buffer = engine.shared_buffer();
                let buffer = buffer.lock();
                let end_ms = buffer.latest_end_ms().unwrap();
                // Like a key press, not exactly where the stored video ends.
                buffer.snapshot(end_ms - 100, 7_000).unwrap()
            };
            let stopping = Instant::now();
            drop(engine);
            let stopped_in = stopping.elapsed();
            let path = directory.path().join(format!("{method}{gpu_surface}.mp4"));
            let report =
                crate::remux::remux_snapshot(&snapshot, None, None, &path, 100, 100).unwrap();
            println!(
                "RESULT {method} gpu_surface={gpu_surface} frames={} longest_gap_ms={} bytes={} stopped_in={stopped_in:?}",
                report.presented_samples,
                report.max_visible_frame_gap_100ns / 10_000,
                report.bytes_written,
            );
            assert_eq!(report.duration_ms, 7_000);
            assert!(report.presented_samples > 0);
            assert!(stopped_in < Duration::from_secs(3));
        }
    }

    /// `cargo test -p clipzy keeps_the_replay -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "needs an active monitor and an H.264 encoder"]
    fn a_change_of_monitor_or_capture_method_keeps_the_replay() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(std::io::stdout)
            .try_init();
        // SAFETY: balanced only by the end of the process.
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }.unwrap();
        let directory = tempfile::tempdir().unwrap();
        for (method, change) in [
            ("wgc", CapturePowerEvent::DisplayChanged),
            ("duplication", CapturePowerEvent::DisplayChanged),
            ("automatic", CapturePowerEvent::BorderFixChanged),
        ] {
            // SAFETY: this test runs alone and sets the variable before the
            // engine creates its threads.
            unsafe { std::env::set_var(CAPTURE_METHOD_ENV, method) };
            let options = CaptureOptions::from_config(&AppConfig::default());
            let engine =
                WindowsCaptureEngine::start(|_| {}, options, &ChosenDevices::default()).unwrap();
            let shared = engine.shared_buffer();
            let wait_until = |end_ms: u64| {
                let started = Instant::now();
                while shared.lock().latest_end_ms().unwrap_or(0) < end_ms {
                    assert!(started.elapsed() < Duration::from_secs(15), "{method}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            };
            wait_until(3_000);
            // The encoder holds the images since the last keyframe.
            std::thread::sleep(Duration::from_millis(700));

            // Windows sends several notifications for one change.
            let events = engine.power_event_sender();
            crate::capture::set_yellow_border_fix(change == CapturePowerEvent::BorderFixChanged);
            for _ in 0..5 {
                events.send(change).unwrap();
                std::thread::sleep(Duration::from_millis(60));
            }
            wait_until(8_000);

            let (clip, origin_100ns) = {
                let buffer = shared.lock();
                assert_eq!(buffer.timeline_generation(), 0);
                assert!(buffer.continuous_start_ms().unwrap() < 100);
                let clip = buffer.snapshot_range(1_000, 7_900).unwrap();
                (clip, buffer.timeline_origin_100ns().unwrap())
            };
            let [first, last] = [clip.segments.first(), clip.segments.last()]
                .map(|segment| segment.unwrap().recording);
            assert_eq!(last, first + 1, "capture must start again only once");

            // The microphone keeps recording while capture starts again.
            let (_, microphone) = engine.shared_audio_buffers();
            let sound = microphone
                .lock()
                .snapshot_range(origin_100ns + 10_000_000, origin_100ns + 79_000_000);
            drop(engine);
            if let Ok(sound) = &sound {
                let longest_silence_100ns = sound
                    .chunks
                    .windows(2)
                    .map(|pair| pair[1].start_100ns - pair[0].end_100ns())
                    .max();
                println!("SOUND {method} longest silence {longest_silence_100ns:?}");
                assert!(longest_silence_100ns.unwrap() < 200_000);
            }
            let path = directory.path().join(format!("{method}.mp4"));
            let report =
                crate::remux::remux_snapshot(&clip, None, sound.as_ref().ok(), &path, 100, 100)
                    .unwrap();
            println!("RESULT {method} {report:?}");
            assert_eq!(report.duration_ms, 6_900);
            assert!(report.max_visible_frame_gap_100ns < 15_000_000);
        }
    }

    /// Some games change the resolution several times while they open.
    /// `cargo test -p clipzy higher_resolution -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "needs an active monitor and an H.264 encoder"]
    fn changes_to_a_higher_resolution_never_bring_the_border_back() {
        // SAFETY: balanced only by the end of the process.
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }.unwrap();
        // SAFETY: this test runs alone and changes the variable before the
        // engine creates its threads.
        unsafe { std::env::remove_var(CAPTURE_METHOD_ENV) };
        crate::capture::set_yellow_border_fix(true);
        DUPLICATION_FAILURES.store(0, Ordering::Relaxed);
        let options = CaptureOptions::from_config(&AppConfig::default());
        let engine =
            WindowsCaptureEngine::start(|_| {}, options, &ChosenDevices::default()).unwrap();
        let shared = engine.shared_buffer();
        let changes = DUPLICATION_FAILURE_LIMIT + 2;
        for change in 1..=changes {
            std::thread::sleep(Duration::from_millis(1_500));
            OUTGROW_SCREEN.store(true, Ordering::Relaxed);
            // Only Desktop Duplication takes the change.
            let started = Instant::now();
            while OUTGROW_SCREEN.load(Ordering::Relaxed) {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "change {change}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        std::thread::sleep(Duration::from_millis(3_000));

        assert_eq!(DUPLICATION_FAILURES.load(Ordering::Relaxed), 0);
        let buffer = shared.lock();
        assert_eq!(buffer.timeline_generation(), 0);
        let clip = buffer
            .snapshot_range(1_000, buffer.latest_end_ms().unwrap())
            .unwrap();
        drop(buffer);
        drop(engine);
        crate::capture::set_yellow_border_fix(false);
        let [first, last] =
            [clip.segments.first(), clip.segments.last()].map(|segment| segment.unwrap().recording);
        assert_eq!(last, first + changes);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mp4");
        let report = crate::remux::remux_snapshot(&clip, None, None, &path, 100, 100).unwrap();
        println!("RESULT {report:?}");
        assert!(report.max_visible_frame_gap_100ns < 15_000_000);
    }

    /// `cargo test -p clipzy each_monitor -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "needs an active monitor and an H.264 encoder"]
    fn each_monitor_can_be_chosen_while_recording() {
        // SAFETY: balanced only by the end of the process.
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }.unwrap();
        for method in ["wgc", "duplication"] {
            // SAFETY: this test runs alone and sets the variable before the
            // engine creates its threads.
            unsafe { std::env::set_var(CAPTURE_METHOD_ENV, method) };
            monitors::choose(None);
            let options = CaptureOptions::from_config(&AppConfig::default());
            let engine =
                WindowsCaptureEngine::start(|_| {}, options, &ChosenDevices::default()).unwrap();
            let shared = engine.shared_buffer();
            let events = engine.power_event_sender();
            let mut others = monitors::connected();
            others.sort_by_key(|monitor| monitor.is_main);
            for (turn, monitor) in others.iter().enumerate() {
                std::thread::sleep(Duration::from_secs(3));
                let generation = shared.lock().timeline_generation();
                assert_eq!(generation, turn as u64);
                if !monitors::choose(Some(monitor.id.clone())) {
                    // With only one monitor there is nothing to change.
                    break;
                }
                events.send(CapturePowerEvent::MonitorChosen).unwrap();
                let started = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                    let buffer = shared.lock();
                    let recorded_ms = buffer.latest_end_ms().unwrap_or(0);
                    if buffer.timeline_generation() > generation && recorded_ms > 1_000 {
                        println!(
                            "{method} {:?} after {:?}",
                            monitor.name(),
                            started.elapsed()
                        );
                        break;
                    }
                    assert!(started.elapsed() < Duration::from_secs(10), "{method}");
                }
            }
            drop(engine);
            monitors::choose(None);
        }
    }
}
