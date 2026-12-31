//! Windows shell integration: single-instance guard, notification-area (tray)
//! icon and the "start with Windows" registration.
//!
//! Everything here is independent from the capture engine. The tray icon owns
//! a hidden top-level window on its own thread so it can receive registered
//! Windows suspend/resume broadcasts without depending on Slint's event loop.

use parking_lot::Mutex;
use std::{
    ffi::c_void,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, ERROR_INVALID_PARAMETER,
            GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM,
        },
        Graphics::Gdi::{
            DISPLAY_DEVICEW, EnumDisplayDevicesW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
            MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint,
            MonitorFromWindow,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateEventW, GetCurrentThreadId, GetExitCodeProcess, INFINITE, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SetEvent,
                WaitForSingleObject,
            },
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
                Shell_NotifyIconW, ShellExecuteW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, DispatchMessageW, EDD_GET_DEVICE_INTERFACE_NAME, GetCursorPos,
                GetMessageW, HICON, IDI_APPLICATION, LoadIconW, MF_STRING, MSG, PostMessageW,
                PostThreadMessageW, RegisterClassW, RegisterWindowMessageW, SW_SHOWNORMAL,
                SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
                TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_LBUTTONDBLCLK,
                WM_LBUTTONUP, WM_NULL, WM_QUIT, WM_RBUTTONUP, WNDCLASSW,
            },
        },
    },
    core::{BOOL, HSTRING, PCWSTR, w},
};

// Windows 8+ power-broadcast opt-in. Merely owning a hidden top-level HWND is
// not sufficient on systems using Desktop Activity Moderator; explicitly
// registering ensures WM_POWERBROADCAST suspend/resume messages are delivered.
#[link(name = "user32")]
unsafe extern "system" {
    #[link_name = "RegisterSuspendResumeNotification"]
    fn register_suspend_resume_notification(recipient: HANDLE, flags: u32) -> HANDLE;
    #[link_name = "UnregisterSuspendResumeNotification"]
    fn unregister_suspend_resume_notification(registration: HANDLE) -> BOOL;
}

/// Command-line flag written into the Windows startup entry so the app opens
/// straight into the tray without showing its window.
pub const MINIMIZED_ARGUMENT: &str = "--minimized";

const SINGLE_INSTANCE_EVENT_NAME: PCWSTR = w!("Local\\clipzy.single-instance");
const TRAY_WINDOW_CLASS: PCWSTR = w!("clipzy.TrayWindow");
const TRAY_TOOLTIP: &str = "clipzy.";
const TRAY_ICON_ID: u32 = 1;
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_POWERBROADCAST_VALUE: u32 = 0x0218;
const WM_DISPLAYCHANGE_VALUE: u32 = 0x007E;
const WM_DEVICECHANGE_VALUE: u32 = 0x0219;
const DBT_DEVNODES_CHANGED_VALUE: usize = 0x0007;
const PBT_APMSUSPEND_VALUE: usize = 0x0004;
const PBT_APMRESUMESUSPEND_VALUE: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC_VALUE: usize = 0x0012;
const DEVICE_NOTIFY_WINDOW_HANDLE_VALUE: u32 = 0x0000;
const MENU_ID_OPEN: usize = 1;
const MENU_ID_QUIT: usize = 2;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "clipzy";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ---------------------------------------------------------------------------
// Single instance
// ---------------------------------------------------------------------------

/// Whether a process id is in use. Errors other than "no such process", such as
/// a process owned by another user, count as running.
pub fn is_process_running(id: u32) -> bool {
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is checked, used for one query, and closed.
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) {
            Ok(process) => {
                let mut exit_code = 0;
                let running = GetExitCodeProcess(process, &mut exit_code).is_err()
                    || exit_code == STILL_ACTIVE;
                let _ = CloseHandle(process);
                running
            }
            Err(error) => error.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}

/// Waits until a process ends and returns whether it did.
pub fn wait_for_process(id: u32, timeout: Duration) -> bool {
    // SAFETY: the handle is checked, used for one wait, and closed.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, id) else {
            return !is_process_running(id);
        };
        let result = WaitForSingleObject(process, timeout.as_millis() as u32);
        let _ = CloseHandle(process);
        result == WAIT_OBJECT_0
    }
}

pub enum InstanceRole {
    /// This process is the only running clipzy.
    Primary(SingleInstance),
    /// Another clipzy is already running; this process should exit.
    Secondary,
}

/// Holds the named event that marks this process as the running instance. The
/// handle is intentionally never closed explicitly: Windows releases it when
/// the process exits, and the watcher thread may still be waiting on it.
pub struct SingleInstance {
    handle_value: usize,
}

/// Creates (or opens) the named event. When it already exists another instance
/// is running; the event is signaled so that instance shows its window, unless
/// this launch was an automatic minimized start.
pub fn acquire_single_instance(signal_existing: bool) -> Result<InstanceRole, String> {
    // SAFETY: a plain named auto-reset event with default security.
    let handle = unsafe { CreateEventW(None, false, false, SINGLE_INSTANCE_EVENT_NAME) }
        .map_err(|error| format!("Could not create the single-instance event: {error}"))?;
    // SAFETY: reads the last-error value set by the CreateEventW call above.
    let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

    if already_running {
        if signal_existing {
            // SAFETY: `handle` is a valid event handle opened above.
            let _ = unsafe { SetEvent(handle) };
        }
        return Ok(InstanceRole::Secondary);
    }

    Ok(InstanceRole::Primary(SingleInstance {
        handle_value: handle.0 as usize,
    }))
}

impl SingleInstance {
    /// Runs `on_show` every time a second launch signals this instance.
    pub fn watch_for_second_launch(&self, on_show: impl Fn() + Send + 'static) {
        let handle_value = self.handle_value;
        let spawned = thread::Builder::new()
            .name("clipzy-instance-watch".to_owned())
            .spawn(move || {
                let handle = HANDLE(handle_value as *mut c_void);
                loop {
                    // SAFETY: the handle stays valid for the life of the process.
                    let result = unsafe { WaitForSingleObject(handle, INFINITE) };
                    if result != WAIT_OBJECT_0 {
                        break;
                    }
                    on_show();
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "A second launch will not show the window");
        }
    }
}

// ---------------------------------------------------------------------------
// Tray icon
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Open,
    Quit,
    SystemSuspend,
    SystemResume,
    DisplayChanged,
}

type TraySink = Box<dyn Fn(TrayCommand) + Send>;

static TRAY_SINK: Mutex<Option<TraySink>> = Mutex::new(None);
/// Opens a web page in the default browser. `explorer.exe` cannot do it: with a long
/// address it shows the Documents folder.
pub fn open_page(address: &str) -> Result<(), String> {
    const SMALLEST_SUCCESS: isize = 33;
    // SAFETY: the strings live until the call returns.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(address),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize >= SMALLEST_SUCCESS {
        Ok(())
    } else {
        Err(windows::core::Error::from_thread().to_string())
    }
}

/// Identity of the monitor clipzy captures, as last seen by the tray window.
static PRIMARY_MONITOR: Mutex<Option<String>> = Mutex::new(None);

/// Records the current monitor and returns whether it replaced another one.
/// While the topology settles Windows may briefly report no monitor; the last
/// known one is kept so the final state decides.
fn captured_monitor_changed(known: &mut Option<String>, current: Option<String>) -> bool {
    let Some(current) = current else {
        return false;
    };
    known
        .replace(current.clone())
        .is_some_and(|previous| previous != current)
}

/// Names the primary monitor by its adapter output and hardware path, neither
/// of which depends on the resolution or refresh rate.
fn primary_monitor_identity() -> Option<String> {
    let text = |value: &[u16]| {
        let length = value
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(value.len());
        String::from_utf16_lossy(&value[..length])
    };
    // SAFETY: every structure is zero-initialized with its size set, and lives
    // for the whole call that fills it.
    unsafe {
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, (&raw mut info).cast()).as_bool() {
            return None;
        }
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !EnumDisplayDevicesW(
            PCWSTR(info.szDevice.as_ptr()),
            0,
            &mut device,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
        .as_bool()
        {
            return None;
        }
        Some(format!(
            "{} {}",
            text(&info.szDevice),
            text(&device.DeviceID)
        ))
    }
}
static TASKBAR_CREATED_MESSAGE: AtomicU32 = AtomicU32::new(0);

pub struct TrayIcon {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl TrayIcon {
    /// Adds the notification-area icon. `on_command` is called on the tray
    /// thread, so it must only hand work over to another thread.
    pub fn start(on_command: impl Fn(TrayCommand) + Send + 'static) -> Result<Self, String> {
        *TRAY_SINK.lock() = Some(Box::new(on_command));

        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let thread = thread::Builder::new()
            .name("clipzy-tray".to_owned())
            .spawn(move || run_tray_thread(ready_tx))
            .map_err(|error| format!("Could not create the tray thread: {error}"))?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(error) => {
                let _ = thread.join();
                Err(format!("The tray thread stopped during startup: {error}"))
            }
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        // SAFETY: the thread created its message queue before reporting ready.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        *TRAY_SINK.lock() = None;
    }
}

fn dispatch(command: TrayCommand) {
    let sink = TRAY_SINK.lock();
    if let Some(sink) = sink.as_ref() {
        sink(command);
    }
}

fn run_tray_thread(ready: mpsc::Sender<Result<u32, String>>) {
    // SAFETY: creates the hidden top-level tray window and owns its message
    // loop on this thread.
    unsafe {
        let thread_id = GetCurrentThreadId();

        let instance = match GetModuleHandleW(None) {
            Ok(instance) => instance,
            Err(error) => {
                let _ = ready.send(Err(format!("GetModuleHandleW failed: {error}")));
                return;
            }
        };

        let class = WNDCLASSW {
            lpfnWndProc: Some(tray_window_proc),
            hInstance: instance.into(),
            lpszClassName: TRAY_WINDOW_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            let _ = ready.send(Err(format!(
                "RegisterClassW failed for the tray window: {}",
                GetLastError().0
            )));
            return;
        }

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            TRAY_WINDOW_CLASS,
            w!("clipzy tray"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(error) => {
                let _ = ready.send(Err(format!("Could not create the tray window: {error}")));
                return;
            }
        };

        // Opt in to suspend/resume broadcasts. On modern Windows versions,
        // top-level windows are not guaranteed to receive these messages unless
        // the process registers (Desktop Activity Moderator).
        let power_registration = {
            let registration = register_suspend_resume_notification(
                HANDLE(hwnd.0),
                DEVICE_NOTIFY_WINDOW_HANDLE_VALUE,
            );
            if registration.0.is_null() {
                tracing::warn!(
                    error = GetLastError().0,
                    "Windows may not tell clipzy when the PC goes to sleep"
                );
                None
            } else {
                Some(registration)
            }
        };

        *PRIMARY_MONITOR.lock() = primary_monitor_identity();

        TASKBAR_CREATED_MESSAGE.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );

        if !add_tray_icon(hwnd) {
            if let Some(registration) = power_registration {
                let _ = unregister_suspend_resume_notification(registration);
            }
            let _ = DestroyWindow(hwnd);
            let _ = ready.send(Err(
                "Shell_NotifyIconW could not add the tray icon".to_owned()
            ));
            return;
        }

        if ready.send(Ok(thread_id)).is_err() {
            remove_tray_icon(hwnd);
            if let Some(registration) = power_registration {
                let _ = unregister_suspend_resume_notification(registration);
            }
            let _ = DestroyWindow(hwnd);
            return;
        }

        let mut message = MSG::default();
        loop {
            let result = GetMessageW(&mut message, None, 0, 0);
            if result.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&message);
            let _ = DispatchMessageW(&message);
        }

        remove_tray_icon(hwnd);
        if let Some(registration) = power_registration {
            if unregister_suspend_resume_notification(registration).as_bool() {
                tracing::info!("No longer listening to sleep and resume");
            } else {
                tracing::warn!(
                    error = GetLastError().0,
                    "Could not stop listening to sleep and resume"
                );
            }
        }
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn tray_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_POWERBROADCAST_VALUE {
        match wparam.0 {
            PBT_APMSUSPEND_VALUE => {
                tracing::info!("Windows is going to sleep");
                dispatch(TrayCommand::SystemSuspend);
                return LRESULT(1);
            }
            PBT_APMRESUMEAUTOMATIC_VALUE | PBT_APMRESUMESUSPEND_VALUE => {
                tracing::info!(power_event = wparam.0, "Windows is awake");
                dispatch(TrayCommand::SystemResume);
                return LRESULT(1);
            }
            _ => {}
        }
    }

    // Restarting capture interrupts the replay, so do it only for a different main
    // monitor. Games change the resolution, and DBT_DEVNODES_CHANGED arrives for
    // any device, even headphones.
    let display_mode_changed = message == WM_DISPLAYCHANGE_VALUE;
    let devices_changed =
        message == WM_DEVICECHANGE_VALUE && wparam.0 == DBT_DEVNODES_CHANGED_VALUE;
    if display_mode_changed || devices_changed {
        let monitor_changed =
            captured_monitor_changed(&mut PRIMARY_MONITOR.lock(), primary_monitor_identity());
        if monitor_changed {
            tracing::info!(message, "The primary monitor changed");
            dispatch(TrayCommand::DisplayChanged);
        }
        return LRESULT(0);
    }

    if message == WM_TRAY_CALLBACK {
        match lparam.0 as u32 {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => dispatch(TrayCommand::Open),
            WM_RBUTTONUP => show_tray_menu(hwnd),
            _ => {}
        }
        return LRESULT(0);
    }

    let taskbar_created = TASKBAR_CREATED_MESSAGE.load(Ordering::Relaxed);
    if taskbar_created != 0 && message == taskbar_created {
        // Explorer restarted: its notification area forgot our icon.
        let _ = add_tray_icon(hwnd);
        return LRESULT(0);
    }

    // SAFETY: default processing for the hidden top-level tray window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn show_tray_menu(hwnd: HWND) {
    // SAFETY: a popup menu created, shown and destroyed on this thread.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_OPEN, w!("Open clipzy."));
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_QUIT, w!("Quit"));

        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let selected = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            cursor.x,
            cursor.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        match selected.0 as usize {
            MENU_ID_OPEN => dispatch(TrayCommand::Open),
            MENU_ID_QUIT => dispatch(TrayCommand::Quit),
            _ => {}
        }
    }
}

fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    }
}

fn add_tray_icon(hwnd: HWND) -> bool {
    let mut data = notify_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY_CALLBACK;
    data.hIcon = load_app_icon();
    data.szTip = fixed_text::<128>(TRAY_TOOLTIP);
    // SAFETY: `data` is a fully initialized, correctly sized NOTIFYICONDATAW.
    unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool()
}

fn remove_tray_icon(hwnd: HWND) {
    let data = notify_data(hwnd);
    // SAFETY: `data` identifies the icon added by `add_tray_icon`.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

/// Id that `winres` gives to the icon of the executable.
const ICON_RESOURCE_ID: usize = 1;

fn load_app_icon() -> HICON {
    embedded_icon().unwrap_or_else(|| {
        tracing::warn!("The clipzy icon is missing; the tray shows a generic one");
        // SAFETY: loads an icon that comes with Windows.
        unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
    })
}

fn embedded_icon() -> Option<HICON> {
    // Windows takes a small number in place of the pointer to a name.
    let id = PCWSTR(std::ptr::without_provenance(ICON_RESOURCE_ID));
    // SAFETY: the module is this executable, which stays loaded.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        LoadIconW(Some(module.into()), id).ok()
    }
}
/// Returns `text` as a NUL-terminated, truncated UTF-16 array by value
/// (NOTIFYICONDATAW is packed on x86, so references to its fields are
/// not allowed).
fn fixed_text<const N: usize>(text: &str) -> [u16; N] {
    let mut destination = [0u16; N];
    for (slot, unit) in destination
        .iter_mut()
        .take(N.saturating_sub(1))
        .zip(text.encode_utf16())
    {
        *slot = unit;
    }
    destination
}

// ---------------------------------------------------------------------------
// Start with Windows
// ---------------------------------------------------------------------------

fn startup_command_value(executable: &Path) -> String {
    format!("\"{}\" {MINIMIZED_ARGUMENT}", executable.display())
}

fn reg_executable() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join("reg.exe")
}

fn run_reg(arguments: &[&str]) -> Result<bool, String> {
    Command::new(reg_executable())
        .args(arguments)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .map_err(|error| format!("Could not run reg.exe: {error}"))
}

/// Registers or removes the per-user Windows startup entry. The entry points
/// to the currently running executable and passes `--minimized`, so clipzy
/// starts directly in the tray. No administrator rights are needed.
pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    if enabled {
        let executable = std::env::current_exe()
            .map_err(|error| format!("Could not locate the clipzy executable: {error}"))?;
        let value = startup_command_value(&executable);
        let registered = run_reg(&[
            "add",
            RUN_KEY,
            "/v",
            RUN_VALUE_NAME,
            "/t",
            "REG_SZ",
            "/d",
            value.as_str(),
            "/f",
        ])?;
        if registered {
            Ok(())
        } else {
            Err("reg.exe could not register clipzy to start with Windows".to_owned())
        }
    } else {
        let removed = run_reg(&["delete", RUN_KEY, "/v", RUN_VALUE_NAME, "/f"])?;
        // `reg delete` fails when the value does not exist, which already is
        // the desired state.
        if removed || !run_reg(&["query", RUN_KEY, "/v", RUN_VALUE_NAME])? {
            Ok(())
        } else {
            Err("reg.exe could not remove the clipzy startup entry".to_owned())
        }
    }
}

/// Whether a game, a video or a presentation is using a whole monitor, or nobody is
/// looking because Windows is locked. It is not a moment to open windows.
pub fn something_fills_the_screen() -> bool {
    use windows::Win32::UI::{
        Shell::{QUNS_ACCEPTS_NOTIFICATIONS, QUNS_QUIET_TIME, SHQueryUserNotificationState},
        WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect},
    };
    // SAFETY: the pointers live until each call returns.
    unsafe {
        if SHQueryUserNotificationState()
            .is_ok_and(|state| state != QUNS_ACCEPTS_NOTIFICATIONS && state != QUNS_QUIET_TIME)
        {
            return true;
        }
        // Windows does not count some borderless games.
        let window = GetForegroundWindow();
        let mut name = [0_u16; 16];
        let length = GetClassNameW(window, &mut name) as usize;
        let name = String::from_utf16_lossy(&name[..length]);
        // The desktop fills the screen too.
        if window.is_invalid() || name == "Progman" || name == "WorkerW" {
            return false;
        }
        let mut area = RECT::default();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        GetWindowRect(window, &mut area).is_ok()
            && GetMonitorInfoW(monitor, &mut info).as_bool()
            && area.left <= info.rcMonitor.left
            && area.top <= info.rcMonitor.top
            && area.right >= info.rcMonitor.right
            && area.bottom >= info.rcMonitor.bottom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_executable_has_its_tray_icon() {
        assert!(embedded_icon().is_some());
    }

    #[test]
    fn startup_command_is_quoted_and_minimized() {
        let value = startup_command_value(Path::new(r"C:\Program Files\clipzy\clipzy.exe"));
        assert_eq!(
            value,
            "\"C:\\Program Files\\clipzy\\clipzy.exe\" --minimized"
        );
    }

    #[test]
    fn fixed_text_truncates_and_keeps_a_nul_terminator() {
        let short: [u16; 8] = fixed_text("clip");
        assert_eq!(&short[..4], &[99, 108, 105, 112]);
        assert_eq!(short[4], 0);

        let truncated: [u16; 4] = fixed_text("clipzy");
        assert_eq!(truncated, [99, 108, 105, 0]);
    }

    #[test]
    fn process_liveness_follows_the_process() {
        assert!(is_process_running(std::process::id()));
        let mut child = Command::new("cmd")
            .args(["/C", "pause"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let id = child.id();
        assert!(is_process_running(id));
        child.kill().unwrap();
        child.wait().unwrap();
        // `child` still holds the process handle here, so the id is not reused.
        assert!(!is_process_running(id));
    }

    #[test]
    fn only_a_different_primary_monitor_restarts_capture() {
        let monitor = |name: &str| Some(name.to_owned());
        let mut known = None;
        // First sighting, then the messages that plugging in headphones sends.
        assert!(!captured_monitor_changed(&mut known, monitor("A")));
        for _ in 0..14 {
            assert!(!captured_monitor_changed(&mut known, monitor("A")));
        }
        assert!(captured_monitor_changed(&mut known, monitor("B")));
        assert!(!captured_monitor_changed(&mut known, monitor("B")));
        // A momentary absence is not a change by itself.
        assert!(!captured_monitor_changed(&mut known, None));
        assert!(!captured_monitor_changed(&mut known, monitor("B")));
        assert!(!captured_monitor_changed(&mut known, None));
        assert!(captured_monitor_changed(&mut known, monitor("A")));
    }

    #[test]
    #[ignore = "needs an active monitor"]
    fn primary_monitor_has_a_stable_identity() {
        let first = primary_monitor_identity().unwrap();
        println!("primary monitor: {first}");
        assert!(first.contains("DISPLAY"));
        assert_eq!(Some(first), primary_monitor_identity());
    }
}
