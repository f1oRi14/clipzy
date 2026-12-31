//! Captures a monitor with DXGI Desktop Duplication.
//!
//! Windows draws a colored border around everything captured with Windows
//! Graphics Capture, and builds older than 20348 (all of Windows 10) cannot hide
//! it. Desktop Duplication has no border, but leaves more to the application:
//! the pointer comes separately, and access is lost whenever a game enters or
//! leaves full screen, the display mode changes, or Windows shows the lock
//! screen or an administrator prompt.
//!
//! Waiting for the next image keeps the Direct3D device locked. The encoder
//! would get less than one frame per second through on that device, so the
//! screen is read with a device of its own and the composed image is shared with
//! the one the rest of the pipeline uses.

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, HMODULE},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Multithread, ID3D11RenderTargetView, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY,
                    DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED,
                DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DRIVER_INTERNAL_ERROR,
                DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, DXGI_ERROR_SESSION_DISCONNECTED,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
                DXGI_OUTPUT_DESC, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIKeyedMutex,
                IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
            },
        },
        System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
    },
    core::{HRESULT, Interface},
};

use crate::{
    gpu_timing::{GpuStepTime, GpuStepTimer},
    pointer_overlay::{PointerOverlay, PointerShape},
};

/// Longest wait for a screen change; also bounds how long stopping takes.
const ACQUIRE_TIMEOUT_MS: u32 = 50;
/// Longest wait for the other device to finish with the shared image. It only
/// expires if the graphics driver stops responding.
const SHARED_IMAGE_TIMEOUT_MS: u32 = 2_000;
/// While the screen itself changes at least this often, the pointer is drawn
/// with each new image. Extra frames for the pointer alone could take the place
/// of a game image.
const POINTER_ONLY_AFTER_100NS: i64 = 500_000; // 50 ms
/// Highest priority on the graphics card for the device that reads the screen.
/// Windows merges screen updates until the copy of the previous one is done, and
/// behind a demanding game that short copy can wait longer than a frame.
const READER_GPU_PRIORITY: i32 = 7;
const REOPEN_INTERVAL: Duration = Duration::from_millis(50);
/// Unexpected failures are retried this long before the session is replaced.
const REOPEN_LIMIT: Duration = Duration::from_secs(10);

/// Decides which screen updates become frames, and their timestamps.
#[derive(Debug, Default)]
struct UpdateTimeline {
    last_image_100ns: i64,
    last_sent_100ns: Option<i64>,
    /// The screen or the pointer changed and no kept frame shows it yet.
    pending: bool,
}

impl UpdateTimeline {
    /// A new screen image is always sent. Its timestamp never precedes the last
    /// frame; an equal one is spread later, like any repeated timestamp.
    fn image(&mut self, timestamp_100ns: i64) -> i64 {
        self.last_image_100ns = timestamp_100ns;
        self.pending = true;
        self.send(timestamp_100ns)
    }

    fn pointer_changed(&mut self, timestamp_100ns: i64) -> Option<i64> {
        self.pending = true;
        self.quiet_screen(timestamp_100ns)
    }

    /// Sends what is still pending once the screen has been quiet for a moment:
    /// the pointer, or an image the frame-rate limit had discarded.
    fn quiet_screen(&mut self, now_100ns: i64) -> Option<i64> {
        let quiet = now_100ns.saturating_sub(self.last_image_100ns) >= POINTER_ONLY_AFTER_100NS;
        let newer = self.last_sent_100ns.is_none_or(|sent| now_100ns > sent);
        (self.pending && quiet && newer).then(|| self.send(now_100ns))
    }

    fn send(&mut self, timestamp_100ns: i64) -> i64 {
        let timestamp = self
            .last_sent_100ns
            .map_or(timestamp_100ns, |sent| timestamp_100ns.max(sent));
        self.last_sent_100ns = Some(timestamp);
        timestamp
    }
}

/// The clock of the capture timestamps, shared with audio: performance counter
/// ticks expressed in 100 ns units.
#[derive(Debug, Clone, Copy)]
struct Clock {
    ticks_per_second: i64,
}

impl Clock {
    fn new() -> Self {
        let mut ticks_per_second = 0;
        // SAFETY: the output outlives the call, which cannot fail since
        // Windows XP.
        let _ = unsafe { QueryPerformanceFrequency(&mut ticks_per_second) };
        Self {
            ticks_per_second: ticks_per_second.max(1),
        }
    }

    fn to_100ns(self, ticks: i64) -> i64 {
        (i128::from(ticks) * 10_000_000 / i128::from(self.ticks_per_second)) as i64
    }

    fn now_100ns(self) -> i64 {
        let mut ticks = 0;
        // SAFETY: the output outlives the call.
        let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
        self.to_100ns(ticks)
    }
}

#[derive(Debug)]
struct OpenError {
    message: String,
    code: Option<HRESULT>,
}

impl OpenError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }

    fn windows(action: &str, error: &windows::core::Error) -> Self {
        Self {
            message: format!("{action}: {error}"),
            code: Some(error.code()),
        }
    }

    /// The lock screen, an administrator prompt or a mode change: access returns
    /// by itself, however long it takes.
    fn is_waiting_for_windows(&self) -> bool {
        self.code.is_some_and(|code| {
            [
                E_ACCESSDENIED,
                DXGI_ERROR_SESSION_DISCONNECTED,
                DXGI_ERROR_MODE_CHANGE_IN_PROGRESS,
            ]
            .contains(&code)
        })
    }
}

fn device_was_lost(code: HRESULT) -> bool {
    [
        DXGI_ERROR_DEVICE_REMOVED,
        DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_DEVICE_HUNG,
        DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    ]
    .contains(&code)
}

/// Finds an output of `adapter` that satisfies `wanted`.
fn find_output(
    adapter: &IDXGIAdapter1,
    wanted: impl Fn(&DXGI_OUTPUT_DESC) -> bool,
) -> Option<(IDXGIOutput, DXGI_OUTPUT_DESC)> {
    // SAFETY: plain enumeration; it ends with an error after the last output.
    unsafe {
        (0..)
            .map_while(|index| adapter.EnumOutputs(index).ok())
            .find_map(|output| {
                let desc = output.GetDesc().ok()?;
                wanted(&desc).then_some((output, desc))
            })
    }
}

fn check_rotation(desc: &DXGI_OUTPUT_DESC) -> Result<(), OpenError> {
    if [DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED].contains(&desc.Rotation) {
        Ok(())
    } else {
        Err(OpenError::new("the monitor is rotated"))
    }
}

/// Creates the device on the graphics card that drives the monitor, which is
/// the only one that can duplicate it.
fn create_device(adapter: &IDXGIAdapter1) -> Result<Gpu, String> {
    let mut last_error = String::new();
    for flags in [
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    ] {
        let (mut device, mut context) = (None, None);
        // SAFETY: every output outlives the call.
        let result = unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match (result, device, context) {
            (Ok(()), Some(device), Some(context)) => return Ok(Gpu { device, context }),
            (Err(error), ..) => last_error = error.to_string(),
            _ => last_error = "Windows returned no device".to_owned(),
        }
    }
    Err(format!(
        "Could not create a Direct3D device on the monitor's graphics card: {last_error}"
    ))
}

fn duplicate(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, OpenError> {
    // Asking only for BGRA8 makes Windows convert HDR screens.
    let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
    // SAFETY: the output and the device belong to the same adapter.
    let modern = output
        .cast::<IDXGIOutput5>()
        .and_then(|output| unsafe { output.DuplicateOutput1(device, 0, &formats) });
    match modern {
        Ok(duplication) => Ok(duplication),
        Err(error) if error.code() == E_ACCESSDENIED => {
            Err(OpenError::windows("Windows denied the screen", &error))
        }
        // Older Windows 10 builds and some drivers only accept this call, which
        // always delivers BGRA8.
        Err(_) => output
            .cast::<IDXGIOutput1>()
            .and_then(|output| unsafe { output.DuplicateOutput(device) })
            .map_err(|error| OpenError::windows("Could not duplicate the screen", &error)),
    }
}

#[derive(Debug, Default)]
struct Pointer {
    visible: bool,
    position: (i32, i32),
}

/// A Direct3D device with its immediate context.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

/// Which device may use the shared image now.
const COMPOSING: u64 = 0;
const DELIVERED: u64 = 1;

/// Waits until `mutex` grants `key`.
fn take_image(mutex: &IDXGIKeyedMutex, key: u64) -> Result<(), String> {
    // The wrapper turns every success code into `Ok`, and a timeout is one.
    // SAFETY: the interface is alive and the method has no other requirements.
    let result = unsafe {
        (Interface::vtable(mutex).AcquireSync)(
            Interface::as_raw(mutex),
            key,
            SHARED_IMAGE_TIMEOUT_MS,
        )
    };
    if result == HRESULT(0) {
        Ok(())
    } else {
        Err(format!(
            "The shared screen image is not available: {result:?}"
        ))
    }
}

fn give_image(mutex: &IDXGIKeyedMutex, key: u64) -> Result<(), String> {
    // SAFETY: called only by the holder of the image.
    unsafe { mutex.ReleaseSync(key) }
        .map_err(|error| format!("Could not hand over the shared screen image: {error}"))
}

/// The screen image being composed, the desktop with the pointer on top. It is
/// one texture seen from both devices, which take turns to use it.
struct Canvas {
    size: (u32, u32),
    texture: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    turn: IDXGIKeyedMutex,
    delivered: ID3D11Texture2D,
    delivered_turn: IDXGIKeyedMutex,
    /// The pipeline is using the image.
    is_delivered: bool,
}

impl Canvas {
    fn new(reader: &Gpu, pipeline: &Gpu, size: (u32, u32)) -> Result<Self, String> {
        let failed = |error| format!("Could not create the shared screen texture: {error}");
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // The same flags as the textures of Windows Graphics Capture, so
            // the rest of the pipeline accepts them alike.
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };
        let (mut texture, mut view, mut delivered) = (None, None, None);
        // SAFETY: the descriptor and the outputs outlive the calls, and both
        // devices belong to the same graphics card.
        unsafe {
            reader
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(failed)?;
            let texture = texture.ok_or("D3D11 returned no screen texture")?;
            reader
                .device
                .CreateRenderTargetView(&texture, None, Some(&mut view))
                .map_err(failed)?;
            let handle = texture
                .cast::<IDXGIResource>()
                .and_then(|resource| resource.GetSharedHandle())
                .map_err(failed)?;
            pipeline
                .device
                .OpenSharedResource(handle, &mut delivered)
                .map_err(failed)?;
            let delivered: ID3D11Texture2D =
                delivered.ok_or("D3D11 did not open the shared screen texture")?;
            Ok(Self {
                size,
                view: view.ok_or("D3D11 returned no screen view")?,
                turn: texture.cast().map_err(failed)?,
                texture,
                delivered_turn: delivered.cast().map_err(failed)?,
                delivered,
                is_delivered: false,
            })
        }
    }

    fn deliver(&mut self) -> Result<(), String> {
        take_image(&self.delivered_turn, DELIVERED)?;
        self.is_delivered = true;
        Ok(())
    }

    fn take_back(&mut self) -> Result<(), String> {
        if std::mem::take(&mut self.is_delivered) {
            give_image(&self.delivered_turn, COMPOSING)?;
        }
        Ok(())
    }
}

/// Number, sum and longest of a kind of wait.
#[derive(Clone, Copy, Default)]
pub struct WaitTimes {
    count: u32,
    total: Duration,
    longest: Duration,
}

impl WaitTimes {
    fn add(&mut self, wait: Duration) {
        self.count += 1;
        self.total += wait;
        self.longest = self.longest.max(wait);
    }

    pub fn average_ms(&self) -> f64 {
        self.total.as_secs_f64() * 1_000.0 / f64::from(self.count.max(1))
    }

    pub fn longest_ms(&self) -> f64 {
        self.longest.as_secs_f64() * 1_000.0
    }
}

#[derive(Clone, Copy, Default)]
pub struct ScreenWaits {
    pub compose: WaitTimes,
    pub deliver: WaitTimes,
}

pub struct ScreenDuplication {
    /// Reads the screen and composes the image; used only by this thread.
    reader: Gpu,
    /// Shared with the encoder and with the supervisor.
    pipeline: Gpu,
    output_name: [u16; 32],
    /// `None` while Windows denies access to the screen.
    duplication: Option<IDXGIOutputDuplication>,
    lost_since: Option<Instant>,
    holds_frame: bool,
    /// The next image is the first one since the duplication was opened.
    first_image: bool,
    /// Frame size of the whole session.
    size: (u32, u32),
    /// The screen no longer fits in `size`, so the session must be replaced.
    outgrown: bool,
    canvas: Canvas,
    overlay: PointerOverlay,
    pointer: Pointer,
    /// Shape to use from the next image on.
    new_shape: Option<PointerShape>,
    shape_buffer: Vec<u8>,
    timeline: UpdateTimeline,
    clock: Clock,
    missed_updates: u64,
    waits: ScreenWaits,
    copy_timer: Mutex<Option<GpuStepTimer>>,
}

impl ScreenDuplication {
    /// Opens the monitor with this `HMONITOR` value.
    pub fn open(monitor: *mut std::ffi::c_void) -> Result<Self, String> {
        // DuplicateOutput1 requires this. It only affects the current thread.
        // SAFETY: the context is a system constant.
        let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        // SAFETY: plain enumeration; it ends with an error after the last card.
        let (adapter, output, desc) = unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|error| format!("Could not list the graphics cards: {error}"))?;
            (0..)
                .map_while(|index| factory.EnumAdapters1(index).ok())
                .find_map(|adapter| {
                    find_output(&adapter, |desc| desc.Monitor.0 == monitor)
                        .map(|(output, desc)| (adapter, output, desc))
                })
                .ok_or("No graphics card drives this monitor")?
        };
        check_rotation(&desc).map_err(|error| error.message)?;
        let reader = create_device(&adapter)?;
        // SAFETY: plain setting on a live device.
        let raised = reader
            .device
            .cast::<IDXGIDevice>()
            .and_then(|device| unsafe { device.SetGPUThreadPriority(READER_GPU_PRIORITY) })
            .is_ok();
        tracing::info!(raised, "Graphics card priority for reading the screen");
        let pipeline = create_device(&adapter)?;
        // The supervisor also uses this device to repeat frames while the screen
        // is static.
        if let Ok(multithread) = pipeline.context.cast::<ID3D11Multithread>() {
            // SAFETY: plain setting on a live context.
            let _ = unsafe { multithread.SetMultithreadProtected(true) };
        }
        let area = desc.DesktopCoordinates;
        let mut size = (
            (area.right - area.left).max(1) as u32,
            (area.bottom - area.top).max(1) as u32,
        );
        let duplication = match duplicate(&output, &reader.device) {
            Ok(duplication) => {
                // SAFETY: plain query on a live duplication.
                let mode = unsafe { duplication.GetDesc() }.ModeDesc;
                size = (mode.Width, mode.Height);
                Some(duplication)
            }
            Err(error) if error.is_waiting_for_windows() => {
                tracing::info!(error = %error.message, "Waiting for access to the screen");
                None
            }
            Err(error) => return Err(error.message),
        };
        let canvas = Canvas::new(&reader, &pipeline, size)?;
        let overlay = PointerOverlay::new(&reader.device, &reader.context)?;
        Ok(Self {
            copy_timer: Mutex::new(GpuStepTimer::new(&reader.device, &reader.context)),
            reader,
            pipeline,
            output_name: desc.DeviceName,
            lost_since: duplication.is_none().then(Instant::now),
            duplication,
            holds_frame: false,
            first_image: true,
            size,
            outgrown: false,
            canvas,
            overlay,
            pointer: Pointer::default(),
            new_shape: None,
            shape_buffer: Vec::new(),
            timeline: UpdateTimeline::default(),
            clock: Clock::new(),
            missed_updates: 0,
            waits: ScreenWaits::default(),
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.pipeline.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.pipeline.context
    }

    /// Current screen image with the pointer. It is smaller than the session
    /// while a game uses a lower resolution. Valid from `next_frame` returning a
    /// timestamp until `frame_handled`.
    /// The copy that the encoder reads, not the one being composed.
    #[allow(clippy::misnamed_getters)]
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.canvas.delivered
    }

    /// Time spent waiting for the shared image, to compose it and to use it.
    pub fn waits(&self) -> ScreenWaits {
        self.waits
    }

    /// Work of the graphics card to copy the screen and draw the pointer, since
    /// the last call.
    pub fn take_copy_gpu_time(&self) -> GpuStepTime {
        self.copy_timer
            .lock()
            .as_mut()
            .map(GpuStepTimer::take)
            .unwrap_or_default()
    }

    /// The session ended because the screen changed to a higher resolution.
    pub fn outgrown(&self) -> bool {
        self.outgrown
    }

    /// Loses the screen, which comes back larger than the session.
    #[cfg(test)]
    pub fn outgrow_for_test(&mut self) {
        self.size = (2, 2);
        self.canvas.size = (2, 2);
        self.lose_access("test");
    }

    /// Images Windows replaced before clipzy could read them.
    pub fn missed_updates(&self) -> u64 {
        self.missed_updates
    }

    /// Ends the use of `texture` and reports whether the frame-rate limit kept
    /// the frame.
    pub fn frame_handled(&mut self, kept: bool) -> Result<(), String> {
        self.timeline.pending &= !kept;
        self.canvas.take_back()
    }

    /// Waits briefly for a screen change and returns the timestamp of the frame
    /// now in `texture`, or `None` when there is nothing to send. An error means
    /// the whole session must be replaced.
    pub fn next_frame(&mut self) -> Result<Option<i64>, String> {
        if self.duplication.is_none() && !self.reopen()? {
            std::thread::sleep(REOPEN_INTERVAL);
            return Ok(None);
        }
        self.canvas.take_back()?;
        let timestamp = self.next_update()?;
        if timestamp.is_some() {
            let started = Instant::now();
            self.canvas.deliver()?;
            self.waits.deliver.add(started.elapsed());
        }
        Ok(timestamp)
    }

    fn next_update(&mut self) -> Result<Option<i64>, String> {
        self.release_frame();
        let Some(duplication) = self.duplication.clone() else {
            return Ok(None);
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: the previous frame was released and the outputs outlive the
        // call.
        match unsafe { duplication.AcquireNextFrame(ACQUIRE_TIMEOUT_MS, &mut info, &mut resource) }
        {
            Ok(()) => self.holds_frame = true,
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                let timestamp = self.timeline.quiet_screen(self.clock.now_100ns());
                if timestamp.is_some() {
                    self.compose(None)?;
                }
                return Ok(timestamp);
            }
            Err(error) if device_was_lost(error.code()) => {
                return Err(format!("The graphics device was lost: {error}"));
            }
            Err(error) => {
                self.lose_access(&error.message());
                return Ok(None);
            }
        }

        if info.LastMouseUpdateTime != 0 {
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
            if self.pointer.visible {
                let position = info.PointerPosition.Position;
                self.pointer.position = (position.x, position.y);
            }
        }
        if info.PointerShapeBufferSize > 0
            && let Err(error) =
                self.read_pointer_shape(&duplication, info.PointerShapeBufferSize as usize)
        {
            tracing::debug!(%error, "Keeping the previous mouse pointer shape");
        }

        let has_image =
            info.LastPresentTime != 0 || (self.first_image && info.AccumulatedFrames > 0);
        if has_image {
            let screen = resource
                .ok_or("Windows delivered a screen update without an image")?
                .cast::<ID3D11Texture2D>()
                .map_err(|error| format!("The screen image is not a texture: {error}"))?;
            self.compose(Some(&screen))?;
            // The first image can carry the time of an old change, or none.
            let timestamp = if self.first_image {
                self.clock.now_100ns()
            } else {
                self.missed_updates += u64::from(info.AccumulatedFrames.saturating_sub(1));
                self.clock.to_100ns(info.LastPresentTime)
            };
            self.first_image = false;
            return Ok(Some(self.timeline.image(timestamp)));
        }
        // Windows can send the pointer first, with a black image. The screen
        // comes a few milliseconds later.
        if self.first_image {
            return Ok(None);
        }
        if info.LastMouseUpdateTime != 0 || info.PointerShapeBufferSize > 0 {
            let changed_at = if info.LastMouseUpdateTime != 0 {
                self.clock.to_100ns(info.LastMouseUpdateTime)
            } else {
                self.clock.now_100ns()
            };
            let timestamp = self.timeline.pointer_changed(changed_at);
            if timestamp.is_some() {
                self.compose(None)?;
            }
            return Ok(timestamp);
        }
        Ok(None)
    }

    /// Updates the image, with a new `screen` or only with the pointer's current
    /// shape and position, and leaves it ready for the pipeline.
    fn compose(&mut self, screen: Option<&ID3D11Texture2D>) -> Result<(), String> {
        let started = Instant::now();
        take_image(&self.canvas.turn, COMPOSING)?;
        self.waits.compose.add(started.elapsed());
        let copy_timer = self.copy_timer.get_mut();
        if let Some(timer) = copy_timer.as_mut() {
            timer.begin();
        }
        if let Some(screen) = screen {
            // SAFETY: both textures belong to this device and have the size and
            // format of the current mode.
            unsafe {
                self.reader
                    .context
                    .CopyResource(&self.canvas.texture, screen);
            }
            self.overlay.screen_replaced();
        }
        self.overlay.erase(&self.canvas.texture);
        if let Some(shape) = self.new_shape.take()
            && let Err(error) = self.overlay.set_shape(&shape)
        {
            tracing::warn!(%error, "Keeping the previous mouse pointer shape");
        }
        if self.pointer.visible {
            self.overlay.draw(
                &self.canvas.texture,
                &self.canvas.view,
                self.canvas.size,
                self.pointer.position,
            );
        }
        if let Some(timer) = copy_timer.as_mut() {
            timer.end();
        }
        give_image(&self.canvas.turn, DELIVERED)
    }

    fn read_pointer_shape(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        bytes: usize,
    ) -> Result<(), String> {
        self.shape_buffer.resize(bytes, 0);
        let mut required = 0;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: the buffer holds `bytes` bytes and the outputs outlive the call.
        unsafe {
            duplication.GetFramePointerShape(
                bytes as u32,
                self.shape_buffer.as_mut_ptr().cast(),
                &mut required,
                &mut info,
            )
        }
        .map_err(|error| format!("Could not read the pointer shape: {error}"))?;
        let shape = PointerShape::decode(&info, &self.shape_buffer)
            .ok_or_else(|| format!("Windows reported an invalid pointer shape: {info:?}"))?;
        self.new_shape = Some(shape);
        Ok(())
    }

    fn release_frame(&mut self) {
        if std::mem::take(&mut self.holds_frame)
            && let Some(duplication) = self.duplication.as_ref()
        {
            // A lost duplication reports it again on the next acquisition.
            // SAFETY: a frame is held.
            let _ = unsafe { duplication.ReleaseFrame() };
        }
    }

    fn lose_access(&mut self, reason: &str) {
        tracing::info!(%reason, "Screen access was interrupted; reconnecting without losing the replay");
        self.holds_frame = false;
        self.duplication = None;
        self.lost_since = Some(Instant::now());
    }

    /// Tries once to duplicate the screen again. `Ok(false)` means not yet.
    fn reopen(&mut self) -> Result<bool, String> {
        let lost_since = *self.lost_since.get_or_insert_with(Instant::now);
        match self.duplicate_again() {
            Ok(duplication) => {
                self.use_mode_of(&duplication)?;
                self.duplication = Some(duplication);
                self.first_image = true;
                self.lost_since = None;
                tracing::info!(
                    interrupted_ms = lost_since.elapsed().as_millis() as u64,
                    width = self.canvas.size.0,
                    height = self.canvas.size.1,
                    "Screen access restored"
                );
                Ok(true)
            }
            Err(error) if error.code.is_some_and(device_was_lost) => Err(error.message),
            Err(error) if error.is_waiting_for_windows() || lost_since.elapsed() < REOPEN_LIMIT => {
                Ok(false)
            }
            Err(error) => Err(format!(
                "Could not recover access to the screen: {}",
                error.message
            )),
        }
    }

    fn duplicate_again(&self) -> Result<IDXGIOutputDuplication, OpenError> {
        // SAFETY: a D3D11 device always has an adapter.
        let adapter = self
            .reader
            .device
            .cast::<IDXGIDevice>()
            .and_then(|device| unsafe { device.GetAdapter() })
            .and_then(|adapter| adapter.cast::<IDXGIAdapter1>())
            .map_err(|error| OpenError::windows("Could not find the graphics card", &error))?;
        // The output object can be outdated after a mode change, so look it up
        // again by its name.
        let (output, desc) = find_output(&adapter, |desc| {
            desc.AttachedToDesktop.as_bool() && desc.DeviceName == self.output_name
        })
        .ok_or_else(|| OpenError::new("the monitor is not connected"))?;
        check_rotation(&desc)?;
        duplicate(&output, &self.reader.device)
    }

    /// Adapts the canvas when the resolution changed while access was lost.
    fn use_mode_of(&mut self, duplication: &IDXGIOutputDuplication) -> Result<(), String> {
        // SAFETY: plain query on a live duplication.
        let mode = unsafe { duplication.GetDesc() }.ModeDesc;
        let size = (mode.Width, mode.Height);
        if size == self.canvas.size {
            return Ok(());
        }
        if size.0 > self.size.0 || size.1 > self.size.1 {
            self.outgrown = true;
            return Err(format!(
                "The screen now has a higher resolution ({}x{})",
                size.0, size.1
            ));
        }
        self.canvas = Canvas::new(&self.reader, &self.pipeline, size)?;
        self.overlay.screen_replaced();
        Ok(())
    }
}

impl Drop for ScreenDuplication {
    fn drop(&mut self) {
        self.release_frame();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    #[test]
    fn a_moving_pointer_never_takes_the_place_of_a_game_image() {
        let mut timeline = UpdateTimeline::default();
        for frame in 0..100 {
            let image = 1_000 * MS + frame * 40 * MS;
            assert_eq!(timeline.image(image), image);
            timeline.pending = false;
            for step in 1..10 {
                assert_eq!(timeline.pointer_changed(image + step * 4 * MS), None);
            }
        }
    }

    #[test]
    fn the_pointer_moves_smoothly_over_a_static_screen() {
        let mut timeline = UpdateTimeline::default();
        timeline.image(1_000 * MS);
        timeline.pending = false;
        let sent = (1..=40)
            .filter_map(|step| timeline.pointer_changed(1_000 * MS + step * 8 * MS))
            .collect::<Vec<_>>();
        assert_eq!(sent.first(), Some(&(1_056 * MS)));
        assert_eq!(sent.len(), 34);
    }

    #[test]
    fn the_last_change_before_a_static_screen_is_sent() {
        let mut timeline = UpdateTimeline::default();
        // The frame-rate limit discards the last image of an animation.
        timeline.image(1_000 * MS);
        assert_eq!(timeline.quiet_screen(1_030 * MS), None);
        assert_eq!(timeline.quiet_screen(1_050 * MS), Some(1_050 * MS));
        // Until a frame is kept it is offered again, and never afterwards.
        assert_eq!(timeline.quiet_screen(1_100 * MS), Some(1_100 * MS));
        timeline.pending = false;
        assert_eq!(timeline.quiet_screen(1_150 * MS), None);
    }

    #[test]
    fn timestamps_never_go_backwards() {
        let mut timeline = UpdateTimeline::default();
        timeline.image(1_000 * MS);
        assert_eq!(timeline.quiet_screen(1_060 * MS), Some(1_060 * MS));
        // Presented before the pointer frame but delivered after it.
        assert_eq!(timeline.image(1_055 * MS), 1_060 * MS);
        assert_eq!(timeline.image(1_070 * MS), 1_070 * MS);
        assert_eq!(timeline.pointer_changed(1_065 * MS), None);
    }

    #[test]
    fn counter_ticks_become_100ns_units_at_any_frequency() {
        for (ticks_per_second, ticks, expected) in [
            (10_000_000, 123_456_789_012, 123_456_789_012),
            (3_579_545, 3_579_545, 10_000_000),
            // A tick count of about 100 years must not overflow.
            (24_000_000, 75_686_400_000_000_000, 31_536_000_000_000_000),
        ] {
            let clock = Clock { ticks_per_second };
            assert_eq!(clock.to_100ns(ticks), expected);
        }
    }

    /// Share of the pixels that are not black.
    fn lit_share(screen: &ScreenDuplication) -> f64 {
        use windows::Win32::Graphics::Direct3D11::*;

        let (width, height) = screen.size;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        unsafe {
            screen
                .device()
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            screen.context().CopyResource(&staging, screen.texture());
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            screen
                .context()
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let lit = (0..height as usize)
                .map(|row| {
                    let start = mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize);
                    std::slice::from_raw_parts(start, width as usize * 4)
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|pixel| pixel[..3].iter().any(|value| *value > 8))
                        .count()
                })
                .sum::<usize>();
            screen.context().Unmap(&staging, 0);
            lit as f64 / f64::from(width * height)
        }
    }

    /// `cargo test -p clipzy screen_is_read -- --ignored --nocapture`
    #[test]
    #[ignore = "needs an active monitor"]
    fn screen_is_read_and_recovers_after_losing_access() {
        let monitor = windows_capture::monitor::Monitor::primary().unwrap();
        let mut screen = ScreenDuplication::open(monitor.as_raw_hmonitor()).unwrap();
        println!("{:?}", screen.size);
        let mut previous = 0;
        for round in 0..3 {
            let started = Instant::now();
            let mut frames = 0;
            let mut first = None;
            while started.elapsed() < Duration::from_millis(700) {
                let Some(timestamp) = screen.next_frame().unwrap() else {
                    continue;
                };
                let age = screen.clock.now_100ns() - timestamp;
                assert!((0..2_000_000).contains(&age), "frame is {age} x 100 ns old");
                assert!(timestamp >= previous);
                previous = timestamp;
                frames += 1;
                first.get_or_insert_with(|| (started.elapsed(), lit_share(&screen)));
                screen.frame_handled(true).unwrap();
            }
            let (delay, lit) = first.expect("no image arrived");
            println!("round {round}: first image after {delay:?}, {lit:.2} lit, {frames} frames");
            assert!(delay < Duration::from_millis(500) && lit > 0.0);
            screen.lose_access("test");
        }
    }
    #[test]
    fn only_temporary_denials_are_waited_for_without_limit() {
        let error = |code| OpenError {
            message: String::new(),
            code: Some(code),
        };
        assert!(error(E_ACCESSDENIED).is_waiting_for_windows());
        assert!(!error(DXGI_ERROR_DEVICE_REMOVED).is_waiting_for_windows());
        assert!(!OpenError::new("rotated").is_waiting_for_windows());
        assert!(device_was_lost(DXGI_ERROR_DEVICE_REMOVED));
        assert!(!device_was_lost(E_ACCESSDENIED));
    }
}
