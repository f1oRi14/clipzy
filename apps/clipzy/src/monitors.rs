//! The connected monitors and which one clipzy records.

use parking_lot::Mutex;
use windows::{
    Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{
            DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC,
            HMONITOR, MONITORINFOEXW,
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
            WindowsAndMessaging::{EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY},
        },
    },
    core::{BOOL, PCWSTR},
};
use windows_capture::monitor::Monitor as CaptureMonitor;

/// The monitor that the user chose. `None` follows the main one.
static CHOSEN: Mutex<Option<String>> = Mutex::new(None);
/// Identity of the monitor being recorded, as last seen.
static RECORDED: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl From<RECT> for Area {
    fn from(area: RECT) -> Self {
        Self {
            left: area.left,
            top: area.top,
            right: area.right,
            bottom: area.bottom,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Monitor {
    handle: usize,
    /// The hardware path. It stays the same after restarting Windows.
    pub id: String,
    /// Names the output of the graphics card, such as `\\.\DISPLAY1`.
    output: String,
    /// In real pixels, whatever the scale of Windows.
    pub area: Area,
    /// What the taskbar leaves free.
    pub free: Area,
    pub is_main: bool,
}

impl Monitor {
    pub fn handle(&self) -> HMONITOR {
        HMONITOR(self.handle as *mut _)
    }

    /// The one that the maker gave it, if Windows knows it.
    pub fn name(&self) -> Option<String> {
        let name = CaptureMonitor::from_raw_hmonitor(self.handle().0).name();
        name.ok().filter(|name| !name.trim().is_empty())
    }

    /// Does not depend on the resolution or the refresh rate.
    fn identity(&self) -> String {
        format!("{} {}", self.output, self.id)
    }
}

pub fn connected() -> Vec<Monitor> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // SAFETY: it is the list that `connected` gave, which is still there.
        unsafe { (*(list.0 as *mut Vec<HMONITOR>)).push(monitor) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the list outlives the call, which ends after the last monitor. The
    // change of context only affects this thread.
    unsafe {
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let list = LPARAM(&raw mut handles as isize);
        let _ = EnumDisplayMonitors(None, None, Some(add), list);
        let monitors = handles.into_iter().filter_map(describe).collect();
        if !before.is_invalid() {
            SetThreadDpiAwarenessContext(before);
        }
        monitors
    }
}

fn describe(handle: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut device = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: both structures have their size set and outlive the calls.
    unsafe {
        if !GetMonitorInfoW(handle, (&raw mut info).cast()).as_bool() {
            return None;
        }
        let output = PCWSTR(info.szDevice.as_ptr());
        if !EnumDisplayDevicesW(output, 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME).as_bool() {
            return None;
        }
    }
    Some(Monitor {
        handle: handle.0 as usize,
        id: text(&device.DeviceID),
        output: text(&info.szDevice),
        area: info.monitorInfo.rcMonitor.into(),
        free: info.monitorInfo.rcWork.into(),
        is_main: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

fn text(value: &[u16]) -> String {
    let length = value.iter().position(|unit| *unit == 0);
    String::from_utf16_lossy(&value[..length.unwrap_or(value.len())])
}

/// The monitor to record: the chosen one or, while it is not connected, the main one.
pub fn recorded() -> Option<Monitor> {
    let chosen = CHOSEN.lock().clone();
    pick(connected(), chosen.as_deref())
}

fn pick(monitors: Vec<Monitor>, chosen: Option<&str>) -> Option<Monitor> {
    let is_chosen = |monitor: &Monitor| Some(monitor.id.as_str()) == chosen;
    let index = monitors
        .iter()
        .position(is_chosen)
        .or_else(|| monitors.iter().position(|monitor| monitor.is_main))?;
    monitors.into_iter().nth(index)
}

/// Returns whether another monitor has to be recorded from now on.
pub fn choose(id: Option<String>) -> bool {
    *CHOSEN.lock() = id;
    recorded_monitor_changed()
}

/// Whether it is another one since the last time. The first time it is not.
pub fn recorded_monitor_changed() -> bool {
    let current = recorded().map(|monitor| monitor.identity());
    is_another(&mut RECORDED.lock(), current)
}

/// While the monitors change, Windows may briefly report none. The last known one
/// is kept, so the final state decides.
fn is_another(known: &mut Option<String>, current: Option<String>) -> bool {
    let Some(current) = current else {
        return false;
    };
    known
        .replace(current.clone())
        .is_some_and(|previous| previous != current)
}

/// Position and size of each monitor in a drawing of this size, which keeps their
/// proportions and stays in the middle.
pub fn drawing(areas: &[Area], width: f32, height: f32) -> Vec<[f32; 4]> {
    let edge = |side: fn(&Area) -> i32| areas.iter().map(side);
    let (Some(left), Some(top), Some(right), Some(bottom)) = (
        edge(|area| area.left).min(),
        edge(|area| area.top).min(),
        edge(|area| area.right).max(),
        edge(|area| area.bottom).max(),
    ) else {
        return Vec::new();
    };
    let total = [(right - left).max(1) as f32, (bottom - top).max(1) as f32];
    let scale = (width / total[0]).min(height / total[1]);
    let margin = [
        (width - total[0] * scale) / 2.0,
        (height - total[1] * scale) / 2.0,
    ];
    let place = |area: &Area| {
        [
            margin[0] + (area.left - left) as f32 * scale,
            margin[1] + (area.top - top) as f32 * scale,
            (area.right - area.left) as f32 * scale,
            (area.bottom - area.top) as f32 * scale,
        ]
    };
    areas.iter().map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: &str, is_main: bool) -> Monitor {
        let area = Area {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        Monitor {
            handle: 0,
            id: id.to_owned(),
            output: String::new(),
            area,
            free: area,
            is_main,
        }
    }

    #[test]
    fn the_main_monitor_replaces_one_that_is_not_connected() {
        let recorded = |chosen| {
            let monitors = vec![monitor("left", false), monitor("main", true)];
            pick(monitors, chosen).unwrap().id
        };
        assert_eq!(recorded(None), "main");
        assert_eq!(recorded(Some("left")), "left");
        assert_eq!(recorded(Some("unplugged")), "main");
        assert!(pick(Vec::new(), Some("left")).is_none());
    }

    #[test]
    fn only_a_different_monitor_restarts_capture() {
        let monitor = |name: &str| Some(name.to_owned());
        let mut known = None;
        // First sighting, then the messages that plugging in headphones sends.
        assert!(!is_another(&mut known, monitor("A")));
        for _ in 0..14 {
            assert!(!is_another(&mut known, monitor("A")));
        }
        assert!(is_another(&mut known, monitor("B")));
        assert!(!is_another(&mut known, monitor("B")));
        // A momentary absence is not a change by itself.
        assert!(!is_another(&mut known, None));
        assert!(!is_another(&mut known, monitor("B")));
        assert!(!is_another(&mut known, None));
        assert!(is_another(&mut known, monitor("A")));
    }

    #[test]
    fn the_drawing_keeps_places_and_proportions() {
        let area = |left, top, right, bottom| Area {
            left,
            top,
            right,
            bottom,
        };
        // One to the left of the main one, like in Windows.
        let two = [area(0, 0, 1920, 1080), area(-1920, 0, 0, 1080)];
        assert_eq!(
            drawing(&two, 384.0, 170.0),
            [[192.0, 31.0, 192.0, 108.0], [0.0, 31.0, 192.0, 108.0]]
        );
        // A tall one is limited by the height.
        assert_eq!(
            drawing(&[area(0, 0, 1080, 1920)], 384.0, 192.0),
            [[138.0, 0.0, 108.0, 192.0]]
        );
        assert!(drawing(&[], 384.0, 170.0).is_empty());
    }

    #[test]
    #[ignore = "needs an active monitor"]
    fn the_connected_monitors_have_stable_identities() {
        let monitors = connected();
        for monitor in &monitors {
            println!("{:?} {monitor:?}", monitor.name());
            assert!(monitor.output.contains("DISPLAY") && !monitor.id.is_empty());
            assert!(monitor.area.right > monitor.area.left);
        }
        assert_eq!(monitors.iter().filter(|monitor| monitor.is_main).count(), 1);
        let ids = |list: &[Monitor]| list.iter().map(Monitor::identity).collect::<Vec<_>>();
        assert_eq!(ids(&monitors), ids(&connected()));
    }
}
