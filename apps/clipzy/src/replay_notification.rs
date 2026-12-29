//! Independent Win32 replay toast.
//!
//! This window is not a Slint Window. It is a tiny, non-activating
//! popup owned by the UI thread. If the foreground window occupies its entire
//! monitor (fullscreen/borderless/exclusive), the toast is skipped: saving is
//! never coupled to notification visibility.

use std::{
    ffi::c_void,
    mem::size_of,
    sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

const CLASS_NAME: &[u16] = &[99, 108, 105, 112, 122, 121, 46, 116, 111, 97, 115, 116, 0];
const WINDOW_WIDTH: i32 = 148;
const WINDOW_HEIGHT: i32 = 30;
const RIGHT_INSET: i32 = 0;
const TOP_OFFSET: i32 = 42;
const ANIMATION_FRAME: Duration = Duration::from_millis(10);
const ANIMATION_FRAMES: u32 = 10;
const HOLD_TIME: Duration = Duration::from_millis(1_850);

const WS_POPUP: u32 = 0x8000_0000;
const WS_EX_TOPMOST: u32 = 0x0000_0008;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const SW_SHOWNOACTIVATE: i32 = 4;
const SW_HIDE: i32 = 0;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_NOOWNERZORDER: u32 = 0x0200;
const HWND_TOPMOST: *mut c_void = -1_isize as *mut c_void;
const MONITOR_DEFAULTTONEAREST: u32 = 2;
const WM_PAINT: u32 = 0x000F;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_NCHITTEST: u32 = 0x0084;
const WM_MOUSEACTIVATE: u32 = 0x0021;
const HTTRANSPARENT: isize = -1;
const MA_NOACTIVATE: isize = 3;
const DT_CENTER: u32 = 0x0000_0001;
const DT_VCENTER: u32 = 0x0000_0004;
const DT_SINGLELINE: u32 = 0x0000_0020;
const TRANSPARENT: i32 = 1;
const FW_SEMIBOLD: i32 = 600;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}
#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}
#[repr(C)]
struct PaintStruct {
    hdc: *mut c_void,
    erase: i32,
    paint: Rect,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}
#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: *mut c_void,
    icon: *mut c_void,
    cursor: *mut c_void,
    background: *mut c_void,
    menu_name: *const u16,
    class_name: *const u16,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: *mut c_void,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> *mut c_void;
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetForegroundWindow() -> *mut c_void;
    fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
    fn MonitorFromWindow(hwnd: *mut c_void, flags: u32) -> *mut c_void;
    fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
    fn SetWindowPos(
        hwnd: *mut c_void,
        after: *mut c_void,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn ShowWindow(hwnd: *mut c_void, command: i32) -> i32;
    fn InvalidateRect(hwnd: *mut c_void, rect: *const Rect, erase: i32) -> i32;
    fn BeginPaint(hwnd: *mut c_void, paint: *mut PaintStruct) -> *mut c_void;
    fn EndPaint(hwnd: *mut c_void, paint: *const PaintStruct) -> i32;
}
#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateSolidBrush(color: u32) -> *mut c_void;
    fn CreatePen(style: i32, width: i32, color: u32) -> *mut c_void;
    fn SelectObject(dc: *mut c_void, object: *mut c_void) -> *mut c_void;
    fn DeleteObject(object: *mut c_void) -> i32;
    fn RoundRect(
        dc: *mut c_void,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        ellipse_w: i32,
        ellipse_h: i32,
    ) -> i32;
    fn SetBkMode(dc: *mut c_void, mode: i32) -> i32;
    fn SetTextColor(dc: *mut c_void, color: u32) -> u32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike_out: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_family: u32,
        face: *const u16,
    ) -> *mut c_void;
    fn DrawTextW(
        dc: *mut c_void,
        text: *const u16,
        count: i32,
        rect: *mut Rect,
        format: u32,
    ) -> i32;
}

static HWND_TOAST: AtomicUsize = AtomicUsize::new(0);
static CURRENT_TOAST: AtomicU8 = AtomicU8::new(Toast::Saved as u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Toast {
    Saved,
    SavedToDesktop,
    DiskFull,
    Failed,
}

impl Toast {
    fn current() -> Self {
        let value = CURRENT_TOAST.load(Ordering::Acquire);
        [Self::Saved, Self::SavedToDesktop, Self::DiskFull]
            .into_iter()
            .find(|toast| *toast as u8 == value)
            .unwrap_or(Self::Failed)
    }

    fn text(self) -> &'static str {
        match self {
            Self::Saved => "CLIP SAVED",
            Self::SavedToDesktop => "SAVED TO DESKTOP",
            Self::DiskFull => "DISK FULL",
            Self::Failed => "SAVE FAILED",
        }
    }

    /// Text color as 0x00BBGGRR.
    fn color(self) -> u32 {
        match self {
            Self::Saved => 0x00F5_F5F5,
            Self::SavedToDesktop => 0x0078_A9C7,
            Self::DiskFull | Self::Failed => 0x00B1_B1F0,
        }
    }
}
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) struct ReplayNotificationController;

impl ReplayNotificationController {
    pub(crate) fn new() -> Self {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = WndClassW {
                style: 0,
                wnd_proc: Some(toast_wnd_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: std::ptr::null_mut(),
                cursor: std::ptr::null_mut(),
                background: std::ptr::null_mut(),
                menu_name: std::ptr::null(),
                class_name: CLASS_NAME.as_ptr(),
            };
            if RegisterClassW(&class) == 0 {
                // ERROR_CLASS_ALREADY_EXISTS is benign when another controller
                // has already registered this process-wide class.
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    CLASS_NAME.as_ptr(),
                    CLASS_NAME.as_ptr(),
                    WS_POPUP,
                    -10_000,
                    -10_000,
                    WINDOW_WIDTH,
                    WINDOW_HEIGHT,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null_mut(),
                );
                if hwnd.is_null() {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "Could not create native replay notification window");
                    return Self;
                }
                HWND_TOAST.store(hwnd as usize, Ordering::Release);
                return Self;
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS_NAME.as_ptr(),
                CLASS_NAME.as_ptr(),
                WS_POPUP,
                -10_000,
                -10_000,
                WINDOW_WIDTH,
                WINDOW_HEIGHT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                tracing::warn!(error = %std::io::Error::last_os_error(), "Could not create native replay notification window");
                return Self;
            }
            HWND_TOAST.store(hwnd as usize, Ordering::Release);
        }
        Self
    }
}

pub(crate) fn publish(toast: Toast) {
    if let Err(error) = slint::invoke_from_event_loop(move || show_notification(toast)) {
        tracing::warn!(%error, "Could not enqueue native replay notification");
    }
}

fn show_notification(toast: Toast) {
    let hwnd = HWND_TOAST.load(Ordering::Acquire) as *mut c_void;
    if hwnd.is_null() {
        return;
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() || foreground_is_fullscreen(foreground) {
        tracing::debug!("Skipping replay toast for fullscreen foreground window");
        return;
    }
    CURRENT_TOAST.store(toast as u8, Ordering::Release);
    unsafe {
        let _ = InvalidateRect(hwnd, std::ptr::null(), 1);
    }
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let mut monitor_info = MonitorInfo {
        size: size_of::<MonitorInfo>() as u32,
        monitor: Rect::default(),
        work: Rect::default(),
        flags: 0,
    };
    let monitor = unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut monitor_info) } == 0 {
        return;
    }
    let target_x = monitor_info.monitor.right - WINDOW_WIDTH - RIGHT_INSET;
    let y = monitor_info.monitor.top + TOP_OFFSET;
    let start_x = monitor_info.monitor.right;
    let result = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            start_x,
            y,
            WINDOW_WIDTH,
            WINDOW_HEIGHT,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    };
    if result == 0 {
        return;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    animate(hwnd as usize, start_x, target_x, y, 0, generation, true);
}

fn foreground_is_fullscreen(hwnd: *mut c_void) -> bool {
    let mut window = Rect::default();
    if unsafe { GetWindowRect(hwnd, &mut window) } == 0 {
        return false;
    }
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return false;
    }
    let mut info = MonitorInfo {
        size: size_of::<MonitorInfo>() as u32,
        monitor: Rect::default(),
        work: Rect::default(),
        flags: 0,
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return false;
    }
    // Conservative by design: skip both exclusive fullscreen and borderless
    // fullscreen. A missed toast is preferable to interrupting a game.
    window.left <= info.monitor.left
        && window.top <= info.monitor.top
        && window.right >= info.monitor.right
        && window.bottom >= info.monitor.bottom
}

fn animate(
    hwnd: usize,
    from_x: i32,
    to_x: i32,
    y: i32,
    frame: u32,
    generation: u64,
    entering: bool,
) {
    if GENERATION.load(Ordering::Acquire) != generation {
        return;
    }
    let p = frame.min(ANIMATION_FRAMES) as f32 / ANIMATION_FRAMES as f32;
    let eased = p * p * (3.0 - 2.0 * p);
    let x = from_x + ((to_x - from_x) as f32 * eased).round() as i32;
    let hwnd = hwnd as *mut c_void;
    if unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            WINDOW_WIDTH,
            WINDOW_HEIGHT,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    } == 0
    {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    }
    if frame < ANIMATION_FRAMES {
        slint::Timer::single_shot(ANIMATION_FRAME, move || {
            animate(
                hwnd as usize,
                from_x,
                to_x,
                y,
                frame + 1,
                generation,
                entering,
            )
        });
    } else if entering {
        slint::Timer::single_shot(HOLD_TIME, move || {
            if GENERATION.load(Ordering::Acquire) == generation {
                animate(
                    hwnd as usize,
                    to_x,
                    to_x + WINDOW_WIDTH,
                    y,
                    0,
                    generation,
                    false,
                );
            }
        });
    } else {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

unsafe extern "system" fn toast_wnd_proc(
    hwnd: *mut c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_ERASEBKGND => 1,
        WM_NCHITTEST => HTTRANSPARENT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE,
        WM_PAINT => {
            let mut ps = PaintStruct {
                hdc: std::ptr::null_mut(),
                erase: 0,
                paint: Rect::default(),
                restore: 0,
                inc_update: 0,
                reserved: [0; 32],
            };
            let toast = Toast::current();
            let dc = unsafe { BeginPaint(hwnd, &mut ps) };
            if !dc.is_null() {
                let brush = unsafe { CreateSolidBrush(0x0008_0808) };
                let pen = unsafe { CreatePen(0, 1, 0x0038_3838) };
                let old_brush = unsafe { SelectObject(dc, brush) };
                let old_pen = unsafe { SelectObject(dc, pen) };
                unsafe {
                    RoundRect(dc, 0, 0, WINDOW_WIDTH, WINDOW_HEIGHT, 7, 7);
                }
                unsafe {
                    SelectObject(dc, old_brush);
                    SelectObject(dc, old_pen);
                    DeleteObject(brush);
                    DeleteObject(pen);
                }
                let face: Vec<u16> = "Segoe UI"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let font = unsafe {
                    CreateFontW(
                        -11,
                        0,
                        0,
                        0,
                        FW_SEMIBOLD,
                        0,
                        0,
                        0,
                        1,
                        0,
                        0,
                        5,
                        0,
                        face.as_ptr(),
                    )
                };
                let old_font = unsafe { SelectObject(dc, font) };
                unsafe {
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, toast.color());
                }
                let text: Vec<u16> = toast.text().encode_utf16().collect();
                let mut rect = Rect {
                    left: 0,
                    top: 0,
                    right: WINDOW_WIDTH,
                    bottom: WINDOW_HEIGHT,
                };
                unsafe {
                    DrawTextW(
                        dc,
                        text.as_ptr(),
                        text.len() as i32,
                        &mut rect,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                unsafe {
                    SelectObject(dc, old_font);
                    DeleteObject(font);
                    EndPaint(hwnd, &ps);
                }
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
