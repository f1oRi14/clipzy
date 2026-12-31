//! Tells that a clip was saved, on the screen and with a sound.
//!
//! The window goes above everything else, games included, without taking the
//! focus or the clicks. The only place it cannot reach is a game in exclusive
//! fullscreen, where Windows shows nothing but the game: there it goes to another
//! monitor and, without one, only the sound works. clipzy does not put code
//! inside games, because anti-cheats ban that.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use clipzy_core::NotificationPlace;
use parking_lot::Mutex;
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
        Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromWindow},
        Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
                SetThreadDpiAwarenessContext,
            },
            Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                GetForegroundWindow, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
                SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
                SetWindowDisplayAffinity, SetWindowPos, ShowWindow, WDA_EXCLUDEFROMCAPTURE,
                WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{Error, PCWSTR, Result, w},
};

use crate::{
    monitors::{self, Area},
    windows_shell::something_fills_the_screen,
};

mod picture;

use picture::{Content, MARGIN, Picture, Rgb};

const CLASS_NAME: PCWSTR = w!("clipzy.notification");
const SAVED_SOUND: &[u8] = include_bytes!("../../../assets/sounds/saved.wav");
const FAILED_SOUND: &[u8] = include_bytes!("../../../assets/sounds/failed.wav");

const GOOD: Rgb = 0x004A_DE80;
const WARNING: Rgb = 0x00D3_AD72;
const BAD: Rgb = 0x00E5_706F;

/// From the edges of the screen to the panel.
const GAP: f32 = 10.0;
/// How far it travels while it appears.
const TRAVEL: f32 = 14.0;

const APPEAR: Duration = Duration::from_millis(260);
const LIGHT_FROM: Duration = Duration::from_millis(160);
const LIGHT: Duration = Duration::from_millis(380);
const LEAVE_AT: Duration = Duration::from_millis(2_300);
const LEAVE: Duration = Duration::from_millis(220);
const MOVING_STEP: Duration = Duration::from_millis(8);
const STILL_STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notice {
    Saved {
        duration_ms: u64,
    },
    SavedToDesktop,
    DiskFull,
    Failed,
    /// Shows how the notifications are.
    Example,
}

impl Notice {
    fn text(self) -> &'static str {
        match self {
            Self::Saved { .. } => "CLIP SAVED",
            Self::SavedToDesktop => "SAVED TO DESKTOP",
            Self::DiskFull => "DISK FULL",
            Self::Failed => "SAVE FAILED",
            Self::Example => "LOOKS LIKE THIS",
        }
    }

    fn detail(self) -> String {
        match self {
            Self::Saved { duration_ms } => length_text(duration_ms),
            _ => String::new(),
        }
    }

    fn light(self) -> Rgb {
        match self {
            Self::Saved { .. } | Self::Example => GOOD,
            Self::SavedToDesktop => WARNING,
            Self::DiskFull | Self::Failed => BAD,
        }
    }

    fn sound(self) -> &'static [u8] {
        match self {
            Self::DiskFull | Self::Failed => FAILED_SOUND,
            Self::Saved { .. } | Self::SavedToDesktop | Self::Example => SAVED_SOUND,
        }
    }
}

/// Written like the length in the window.
fn length_text(duration_ms: u64) -> String {
    let seconds = (duration_ms + 500) / 1_000;
    match (seconds / 60, seconds % 60) {
        (0, seconds) => format!("{seconds} S"),
        (minutes, 0) => format!("{minutes} MIN"),
        (minutes, seconds) => format!("{minutes}:{seconds:02}"),
    }
}

/// Can be used from any thread.
#[derive(Clone)]
pub(crate) struct Notifier {
    sender: Sender<(Notice, NotificationPlace)>,
    visible: Arc<AtomicBool>,
    place: Arc<Mutex<NotificationPlace>>,
    /// From 0 to 100. Nothing plays at 0.
    volume: Arc<AtomicU8>,
}

impl Notifier {
    pub(crate) fn start(visible: bool, place: NotificationPlace, volume: u8) -> Self {
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("clipzy-notification".to_owned())
            .spawn(move || show_notices(&receiver));
        if let Err(error) = worker {
            tracing::warn!(%error, "There will be no notifications");
        }
        Self {
            sender,
            visible: Arc::new(visible.into()),
            place: Arc::new(Mutex::new(place)),
            volume: Arc::new(volume.into()),
        }
    }

    pub(crate) fn notify(&self, notice: Notice) {
        play(notice.sound(), self.volume.load(Ordering::Relaxed));
        if self.visible.load(Ordering::Relaxed) {
            self.show(notice);
        }
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    pub(crate) fn set_place(&self, place: NotificationPlace) {
        *self.place.lock() = place;
    }

    pub(crate) fn set_volume(&self, volume: u8) {
        self.volume.store(volume, Ordering::Relaxed);
    }

    fn show(&self, notice: Notice) {
        // It fails only if the thread could not start, which is in the log.
        let _ = self.sender.send((notice, *self.place.lock()));
    }
}

/// Does not wait for the sound to end.
fn play(sound: &'static [u8], volume: u8) {
    if volume == 0 {
        return;
    }
    let playing = thread::Builder::new()
        .name("clipzy-sound".to_owned())
        .spawn(move || {
            let sound = at_volume(sound, volume);
            // With SND_MEMORY, the name is the address of the sound.
            let name = PCWSTR(sound.as_ptr().cast());
            // SAFETY: SND_SYNC returns after the last use of the sound.
            let played = unsafe { PlaySoundW(name, None, SND_MEMORY | SND_SYNC | SND_NODEFAULT) };
            if !played.as_bool() {
                tracing::warn!("Windows could not play the sound of the notification");
            }
        });
    if let Err(error) = playing {
        tracing::warn!(%error, "Could not play the sound of the notification");
    }
}

/// The ear notices a change more in quiet sounds than in loud ones, so the volume is
/// squared to make every part of the slider useful.
fn at_volume(sound: &[u8], volume: u8) -> Vec<u8> {
    const HEADER: usize = 44;
    let gain = (f32::from(volume) / 100.0).powi(2);
    let (header, samples) = sound.split_at(HEADER);
    let mut changed = header.to_vec();
    changed.extend(samples.as_chunks().0.iter().flat_map(|sample| {
        let sample = i16::from_le_bytes(*sample);
        ((f32::from(sample) * gain).round() as i16).to_le_bytes()
    }));
    changed
}

fn show_notices(receiver: &Receiver<(Notice, NotificationPlace)>) {
    // SAFETY: it only changes this thread. Without it, Windows would stretch the
    // picture on screens that are not at 100 %.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut next = receiver.recv().ok();
    while let Some((notice, place)) = next {
        next = match show_notice(notice, place, receiver) {
            Ok(Some(newer)) => Some(newer),
            Ok(None) => receiver.recv().ok(),
            Err(error) => {
                tracing::warn!(%error, ?notice, "Could not show the notification");
                receiver.recv().ok()
            }
        };
    }
}

/// Returns the notice that arrived meanwhile, which takes its place.
fn show_notice(
    notice: Notice,
    place: NotificationPlace,
    receiver: &Receiver<(Notice, NotificationPlace)>,
) -> Result<Option<(Notice, NotificationPlace)>> {
    let screen = Screen::find()?;
    let content = Content {
        text: notice.text(),
        detail: &notice.detail(),
        light: notice.light(),
    };
    let picture = Picture::new(&content, screen.scale)?;
    // The window exists only while it shows. One that waits hidden would have to
    // answer the messages that Windows sends to all of them.
    let window = NoticeWindow::new()?;
    let start = Instant::now();
    let mut drawn = None;
    loop {
        let look = Look::at(start.elapsed());
        if look.gone {
            return Ok(None);
        }
        if drawn != Some(look) {
            if drawn.is_none_or(|last: Look| last.light != look.light) {
                picture.draw(look.light)?;
            }
            let corner = screen.corner(place, picture.size(), look.away);
            picture.show(window.0, corner, &screen.area, look.opacity)?;
            if drawn.is_none() {
                window.appear();
            }
            drawn = Some(look);
        }
        window.stay_on_top()?;
        window.answer_messages();
        let step = if look.moving { MOVING_STEP } else { STILL_STEP };
        match receiver.recv_timeout(step) {
            Ok(newer) => return Ok(Some(newer)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

/// How the notification is at one moment. The numbers go from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    opacity: f32,
    /// How far it still is from its place.
    away: f32,
    light: f32,
    moving: bool,
    gone: bool,
}

impl Look {
    fn at(elapsed: Duration) -> Self {
        let part = |from: Duration, length: Duration| {
            let part = elapsed.saturating_sub(from).as_secs_f32() / length.as_secs_f32();
            part.min(1.0)
        };
        let appeared = part(Duration::ZERO, APPEAR);
        let left = part(LEAVE_AT, LEAVE);
        let light = part(LIGHT_FROM, LIGHT);
        Self {
            opacity: appeared * (1.0 - left),
            // Fast at first, and slower as it arrives.
            away: (1.0 - appeared).powi(3) + left * left,
            light: light * light * (3.0 - 2.0 * light),
            moving: light < 1.0 || left > 0.0,
            gone: left >= 1.0,
        }
    }
}

/// The monitor that shows the notification.
struct Screen {
    area: Area,
    /// Where the notification fits: over the taskbar only if a game covers it.
    free: Area,
    scale: f32,
}

impl Screen {
    /// The one being recorded, unless a game in exclusive fullscreen covers it.
    fn find() -> Result<Self> {
        // SAFETY: neither call receives pointers.
        let (in_use, state) = unsafe {
            (
                MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY),
                SHQueryUserNotificationState(),
            )
        };
        let covered = state.is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN);
        let recorded =
            monitors::recorded().ok_or_else(|| Error::new(E_FAIL, "there is no monitor"))?;
        let is_free = |monitor: &monitors::Monitor| monitor.handle() != in_use;
        let monitor = if covered && !is_free(&recorded) {
            let other = monitors::connected().into_iter().find(is_free);
            other.unwrap_or(recorded)
        } else {
            recorded
        };
        let (mut dpi, mut dpi_y) = (96, 96);
        // SAFETY: the pointers live until the call returns.
        unsafe { GetDpiForMonitor(monitor.handle(), MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y)? };
        let is_full = !is_free(&monitor) && something_fills_the_screen();
        Ok(Self {
            area: monitor.area,
            free: if is_full { monitor.area } else { monitor.free },
            scale: dpi as f32 / 96.0,
        })
    }

    /// Of the picture, which is larger than the panel. It arrives from the nearest
    /// edge.
    fn corner(&self, place: NotificationPlace, picture: SIZE, away: f32) -> POINT {
        use NotificationPlace::{Bottom, BottomLeft, BottomRight, Top, TopLeft, TopRight};
        let pixels = |length: f32| (length * self.scale).round() as i32;
        let area = &self.free;
        // The panel goes this far from the edge, and its shadow beyond it.
        let edge = pixels(GAP - MARGIN);
        let travel = pixels(TRAVEL * away);
        let x = match place {
            TopLeft | BottomLeft => area.left + edge - travel,
            Top | Bottom => (area.left + area.right - picture.cx) / 2,
            TopRight | BottomRight => area.right - picture.cx - edge + travel,
        };
        let top = area.top + edge;
        let bottom = area.bottom - picture.cy - edge;
        let y = match place {
            TopLeft | TopRight => top,
            Top => top - travel,
            BottomLeft | BottomRight => bottom,
            Bottom => bottom + travel,
        };
        POINT { x, y }
    }
}

struct NoticeWindow(HWND);

impl NoticeWindow {
    fn new() -> Result<Self> {
        // SAFETY: the class name is a constant, and `window_messages` has the
        // signature that Windows expects.
        let window = unsafe {
            let instance = GetModuleHandleW(None)?;
            // From the second time on it fails, because the class is there.
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_messages),
                hInstance: instance.into(),
                lpszClassName: CLASS_NAME,
                ..Default::default()
            });
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                CLASS_NAME,
                CLASS_NAME,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?
        };
        // Keeps it out of the clips. Windows 10 before version 2004 cannot.
        // SAFETY: the window belongs to this thread.
        if let Err(error) = unsafe { SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) } {
            tracing::debug!(%error, "The notification will be visible in the next clip");
        }
        Ok(Self(window))
    }

    fn appear(&self) {
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { ShowWindow(self.0, SW_SHOWNOACTIVATE) };
    }

    /// Some games put themselves on top again and again.
    fn stay_on_top(&self) -> Result<()> {
        let flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE;
        // SAFETY: the window belongs to this thread.
        unsafe { SetWindowPos(self.0, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) }
    }

    fn answer_messages(&self) {
        let mut message = MSG::default();
        // SAFETY: `message` lives until the calls return.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
    }
}

impl Drop for NoticeWindow {
    fn drop(&mut self) {
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

unsafe extern "system" fn window_messages(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: these are the arguments that Windows gave.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTICES: [Notice; 5] = [
        Notice::Saved {
            duration_ms: 30_000,
        },
        Notice::SavedToDesktop,
        Notice::DiskFull,
        Notice::Failed,
        Notice::Example,
    ];

    #[test]
    fn the_length_is_written_like_in_the_window() {
        for (duration_ms, expected) in [
            (9_188, "9 S"),
            (30_000, "30 S"),
            (59_700, "1 MIN"),
            (65_000, "1:05"),
            (120_000, "2 MIN"),
        ] {
            assert_eq!(length_text(duration_ms), expected);
        }
    }

    #[test]
    fn the_volume_changes_only_the_samples() {
        let peak = |sound: &[u8]| {
            let samples = sound[44..].as_chunks().0.iter();
            let samples = samples.map(|sample| i16::from_le_bytes(*sample));
            samples.map(i16::unsigned_abs).max().unwrap()
        };
        for sound in [SAVED_SOUND, FAILED_SOUND] {
            assert_eq!(&sound[36..40], b"data");
            assert_eq!(at_volume(sound, 100), sound);
            let half = at_volume(sound, 50);
            assert_eq!(half[..44], sound[..44]);
            assert_eq!(half.len(), sound.len());
            assert!(peak(&half).abs_diff(peak(sound) / 4) <= 1);
        }
    }

    #[test]
    fn every_notice_can_be_drawn() {
        for scale in [1.0, 1.25, 2.0] {
            for notice in NOTICES {
                let content = Content {
                    text: notice.text(),
                    detail: &notice.detail(),
                    light: notice.light(),
                };
                let picture = Picture::new(&content, scale).unwrap();
                picture.draw(0.0).unwrap();
                picture.draw(1.0).unwrap();
                let size = picture.size();
                assert!(size.cx as f32 > 180.0 * scale && size.cy as f32 > 80.0 * scale);
            }
        }
    }

    #[test]
    fn it_goes_to_the_chosen_place() {
        use NotificationPlace::{Bottom, BottomLeft, BottomRight, Top, TopLeft, TopRight};
        // A monitor to the left of the main one, with a taskbar.
        let area = Area {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let screen = Screen {
            area,
            free: Area {
                bottom: 1032,
                ..area
            },
            scale: 1.0,
        };
        let size = SIZE { cx: 260, cy: 100 };
        for (place, still, arriving) in [
            (TopLeft, (-1934, -14), (-1948, -14)),
            (Top, (-1090, -14), (-1090, -28)),
            (TopRight, (-246, -14), (-232, -14)),
            (BottomLeft, (-1934, 946), (-1948, 946)),
            (Bottom, (-1090, 946), (-1090, 960)),
            (BottomRight, (-246, 946), (-232, 946)),
        ] {
            for (away, expected) in [(0.0, still), (1.0, arriving)] {
                let corner = screen.corner(place, size, away);
                assert_eq!((corner.x, corner.y), expected, "{place:?}");
            }
        }
    }

    #[test]
    fn it_appears_stays_and_leaves() {
        let start = Look::at(Duration::ZERO);
        assert_eq!((start.opacity, start.away, start.light), (0.0, 1.0, 0.0));

        let still = Look::at(Duration::from_secs(1));
        assert_eq!((still.opacity, still.away, still.light), (1.0, 0.0, 1.0));
        assert!(!still.moving);

        assert!(Look::at(LEAVE_AT + LEAVE / 2).moving);
        assert!(Look::at(LEAVE_AT + LEAVE).gone);
    }

    /// `cargo test -p clipzy six_places -- --ignored --test-threads=1`
    #[test]
    #[ignore = "shows notifications on the screen"]
    fn it_shows_in_the_six_places_of_the_screen() {
        use windows::Win32::{
            Foundation::RECT,
            UI::WindowsAndMessaging::{FindWindowW, GetWindowRect},
        };
        // SAFETY: it only changes this thread.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let screen = monitors::recorded().unwrap().area;
        let notifier = Notifier::start(true, NotificationPlace::TopRight, 0);
        for place in NotificationPlace::ALL {
            notifier.set_place(place);
            notifier.notify(Notice::Example);
            thread::sleep(Duration::from_millis(900));
            let mut area = RECT::default();
            // SAFETY: the area outlives the call.
            unsafe {
                let window = FindWindowW(CLASS_NAME, None).unwrap();
                GetWindowRect(window, &mut area).unwrap();
            }
            println!("{place:?} {area:?}");
            // Not even the shadow goes to the next monitor.
            assert!(area.left >= screen.left && area.right <= screen.right);
            assert!(area.top >= screen.top && area.bottom <= screen.bottom);
        }
    }
}
