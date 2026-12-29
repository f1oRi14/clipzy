//! System-wide Windows hotkey registration for replay saving.
//!
//! RegisterHotKey delivers WM_HOTKEY to the registering thread when the
//! application does not associate the shortcut with a window. Keeping this
//! message loop on its own thread avoids coupling it to Slint's event loop.

use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    System::{
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        SystemInformation::GetTickCount,
        Threading::GetCurrentThreadId,
    },
    UI::{
        Input::KeyboardAndMouse::{
            HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
            RegisterHotKey, UnregisterHotKey,
        },
        WindowsAndMessaging::{
            GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_HOTKEY, WM_QUIT,
        },
    },
};

const HOTKEY_ID: i32 = 0x4C5A;
const WM_CLIPZY_RECONFIGURE_HOTKEY: u32 = 0x8000 + 0x51;
const HNS_PER_SECOND: i128 = 10_000_000;

struct HotkeyRegistration {
    label: String,
    virtual_key: u32,
    modifiers: HOT_KEY_MODIFIERS,
}

enum HotkeyCommand {
    Replace {
        registration: HotkeyRegistration,
        response: mpsc::Sender<Result<(), String>>,
    },
}

pub struct GlobalHotkeyListener {
    thread_id: u32,
    commands: mpsc::Sender<HotkeyCommand>,
    thread: Option<JoinHandle<()>>,
}

impl GlobalHotkeyListener {
    pub fn start(
        label: &str,
        on_pressed: impl Fn(Option<i64>, Instant) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let (virtual_key, modifiers) = parse_hotkey(label)?;
        let initial_registration = HotkeyRegistration {
            label: label.to_owned(),
            virtual_key,
            modifiers,
        };
        let on_pressed = std::sync::Arc::new(on_pressed);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let (command_tx, command_rx) = mpsc::channel::<HotkeyCommand>();

        let thread = thread::Builder::new()
            .name("clipzy-global-hotkey".to_owned())
            .spawn(move || {
                let thread_id = unsafe { GetCurrentThreadId() };
                // Force creation of this thread's message queue before the UI
                // thread can later post WM_QUIT during shutdown.
                let mut message = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                }

                let mut active_registration = initial_registration;
                if let Err(error) = unsafe {
                    RegisterHotKey(None, HOTKEY_ID, active_registration.modifiers, active_registration.virtual_key)
                } {
                    tracing::error!(
                        hotkey = %active_registration.label,
                        virtual_key = active_registration.virtual_key,
                        modifiers = ?active_registration.modifiers,
                        %error,
                        "Windows did not accept the hotkey"
                    );
                    let _ = ready_tx.send(Err(format!(
                        "Could not register global shortcut '{}': {error}. The shortcut may already be in use.",
                        active_registration.label
                    )));
                    return;
                }

                tracing::info!(
                    hotkey = %active_registration.label,
                    thread_id,
                    "Hotkey ready"
                );

                if ready_tx.send(Ok(thread_id)).is_err() {
                    let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
                    return;
                }

                loop {
                    let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
                    if result.0 == 0 {
                        break;
                    }
                    if result.0 == -1 {
                        tracing::error!("The hotkey thread stopped receiving messages");
                        break;
                    }
                    if message.message == WM_CLIPZY_RECONFIGURE_HOTKEY {
                        while let Ok(command) = command_rx.try_recv() {
                            match command {
                                HotkeyCommand::Replace { registration, response } => {
                                    let result = replace_registration(&mut active_registration, registration);
                                    let _ = response.send(result);
                                }
                            }
                        }
                    } else if message.message == WM_HOTKEY && message.wParam.0 as i32 == HOTKEY_ID {
                        tracing::info!(
                            hotkey = %active_registration.label,
                            w_param = message.wParam.0,
                            l_param = message.lParam.0,
                            message_time_ms = message.time,
                            "Hotkey pressed"
                        );
                        let callback_result = std::panic::catch_unwind(
                            std::panic::AssertUnwindSafe(|| {
                                match message_qpc_timestamp_100ns(message.time) {
                                    Ok((timestamp_100ns, pressed_at)) => on_pressed(Some(timestamp_100ns), pressed_at),
                                    Err(error) => {
                                        tracing::error!(%error, "Could not tell when the hotkey was pressed");
                                        on_pressed(None, Instant::now());
                                    }
                                }
                            }),
                        );
                        if callback_result.is_err() { tracing::error!("Handling the hotkey panicked"); }
                    }
                }

                if let Err(error) = unsafe { UnregisterHotKey(None, HOTKEY_ID) } {
                    tracing::warn!(%error, "Could not release the hotkey");
                }
            })
            .map_err(|error| format!("Could not create the global hotkey thread: {error}"))?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                commands: command_tx,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(error) => {
                let _ = thread.join();
                Err(format!(
                    "The global hotkey thread stopped during startup: {error}"
                ))
            }
        }
    }
}

/// Converts the timestamp of the currently-dispatched WM_HOTKEY message to
/// the same 100-nanosecond QPC clock used by WGC's SystemRelativeTime.
/// The MSG.time field preserves when Windows queued the message; the current
/// GetTickCount value lets us backdate a high-resolution QPC sample to that
/// message time instead of using the later callback-dispatch time.
fn message_qpc_timestamp_100ns(message_tick_ms: u32) -> Result<(i64, Instant), String> {
    let current_tick_ms = unsafe { GetTickCount() };
    let message_age_ms = current_tick_ms.wrapping_sub(message_tick_ms);

    let mut qpc_now = 0_i64;
    let mut qpc_frequency = 0_i64;
    unsafe { QueryPerformanceCounter(&mut qpc_now) }
        .map_err(|error| format!("QueryPerformanceCounter failed: {error}"))?;
    unsafe { QueryPerformanceFrequency(&mut qpc_frequency) }
        .map_err(|error| format!("QueryPerformanceFrequency failed: {error}"))?;

    let timestamp_100ns = qpc_timestamp_at_message_100ns(qpc_now, qpc_frequency, message_age_ms)
        .ok_or_else(|| "WM_HOTKEY could not be mapped to a valid QPC timestamp".to_owned())?;
    let received_at = Instant::now();
    let pressed_at = received_at
        .checked_sub(Duration::from_millis(u64::from(message_age_ms)))
        .unwrap_or(received_at);

    Ok((timestamp_100ns, pressed_at))
}

fn qpc_timestamp_at_message_100ns(
    qpc_now: i64,
    qpc_frequency: i64,
    message_age_ms: u32,
) -> Option<i64> {
    if qpc_now <= 0 || qpc_frequency <= 0 {
        return None;
    }
    let frequency = i128::from(qpc_frequency);
    let age_qpc = i128::from(message_age_ms).checked_mul(frequency)? / 1_000;
    let message_qpc = i128::from(qpc_now).checked_sub(age_qpc)?;
    if message_qpc < 0 {
        return None;
    }
    let timestamp_100ns = message_qpc.checked_mul(HNS_PER_SECOND)? / frequency;
    i64::try_from(timestamp_100ns).ok()
}

impl GlobalHotkeyListener {
    /// Change the shortcut on the existing message-loop thread. Registration is
    /// transactional: if Windows rejects the new chord, the previous chord is
    /// restored before the UI is told that Apply Settings failed.
    pub fn set_hotkey(&self, label: &str) -> Result<(), String> {
        let (virtual_key, modifiers) = parse_hotkey(label)?;
        let (response_tx, response_rx) = mpsc::channel();
        self.commands
            .send(HotkeyCommand::Replace {
                registration: HotkeyRegistration {
                    label: label.to_owned(),
                    virtual_key,
                    modifiers,
                },
                response: response_tx,
            })
            .map_err(|error| format!("The global hotkey listener is not available: {error}"))?;
        unsafe {
            PostThreadMessageW(
                self.thread_id,
                WM_CLIPZY_RECONFIGURE_HOTKEY,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .map_err(|error| format!("Could not signal the global hotkey thread: {error}"))?;
        response_rx.recv().map_err(|error| {
            format!("The global hotkey thread did not confirm the new shortcut: {error}")
        })?
    }
}

fn replace_registration(
    active: &mut HotkeyRegistration,
    next: HotkeyRegistration,
) -> Result<(), String> {
    if let Err(error) = unsafe { UnregisterHotKey(None, HOTKEY_ID) } {
        return Err(format!(
            "Could not release the current global shortcut '{}': {error}",
            active.label
        ));
    }
    match unsafe { RegisterHotKey(None, HOTKEY_ID, next.modifiers, next.virtual_key) } {
        Ok(()) => {
            tracing::info!(previous_hotkey = %active.label, next_hotkey = %next.label, "Hotkey changed");
            *active = next;
            Ok(())
        }
        Err(register_error) => {
            tracing::warn!(attempted_hotkey = %next.label, %register_error, "Windows did not accept the new hotkey; keeping the previous one");
            match unsafe { RegisterHotKey(None, HOTKEY_ID, active.modifiers, active.virtual_key) } {
                Ok(()) => Err(format!(
                    "Could not register global shortcut '{}': {register_error}. The previous shortcut '{}' is still active.",
                    next.label, active.label
                )),
                Err(rollback_error) => Err(format!(
                    "Could not register global shortcut '{}': {register_error}. Restoring previous shortcut '{}' also failed: {rollback_error}.",
                    next.label, active.label
                )),
            }
        }
    }
}

impl Drop for GlobalHotkeyListener {
    fn drop(&mut self) {
        if let Err(error) =
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
        {
            tracing::warn!(%error, "Could not stop the hotkey thread");
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("The hotkey thread panicked");
        }
    }
}

fn parse_hotkey(label: &str) -> Result<(u32, HOT_KEY_MODIFIERS), String> {
    let parts: Vec<&str> = label.split(" + ").collect();
    if parts.is_empty() || parts.len() > 5 || parts.iter().any(|part| part.is_empty()) {
        return Err(format!("Unsupported global shortcut '{label}'"));
    }

    let mut modifiers = MOD_NOREPEAT;
    let mut seen = [false; 4];
    for modifier in &parts[..parts.len() - 1] {
        let (index, flag) = match *modifier {
            "CTRL" => (0, MOD_CONTROL),
            "ALT" => (1, MOD_ALT),
            "SHIFT" => (2, MOD_SHIFT),
            "WIN" => (3, MOD_WIN),
            _ => return Err(format!("Unsupported modifier '{modifier}' in '{label}'")),
        };
        if seen[index] {
            return Err(format!("Duplicate modifier '{modifier}' in '{label}'"));
        }
        seen[index] = true;
        modifiers |= flag;
    }

    let key = parts[parts.len() - 1];
    let (virtual_key, key_needs_shift) = virtual_key_code(key).ok_or_else(|| {
        format!("The key '{key}' cannot be registered as a Windows global shortcut")
    })?;
    if key == "BACKTAB" || key_needs_shift {
        modifiers |= MOD_SHIFT;
    }

    Ok((virtual_key, modifiers))
}

fn virtual_key_code(key: &str) -> Option<(u32, bool)> {
    if let Some(number) = key
        .strip_prefix('F')
        .and_then(|part| part.parse::<u32>().ok())
    {
        return (1..=24)
            .contains(&number)
            .then_some((0x70 + number - 1, false));
    }

    if key.len() == 1 {
        let character = key.as_bytes()[0].to_ascii_uppercase();
        if character.is_ascii_alphanumeric() {
            return Some((u32::from(character), false));
        }
        return Some(match character as char {
            ';' => (0xBA, false), // VK_OEM_1
            ':' => (0xBA, true),
            '=' => (0xBB, false), // VK_OEM_PLUS
            '+' => (0xBB, true),
            ',' => (0xBC, false), // VK_OEM_COMMA
            '<' => (0xBC, true),
            '-' => (0xBD, false), // VK_OEM_MINUS
            '_' => (0xBD, true),
            '.' => (0xBE, false), // VK_OEM_PERIOD
            '>' => (0xBE, true),
            '/' => (0xBF, false), // VK_OEM_2
            '?' => (0xBF, true),
            '`' => (0xC0, false), // VK_OEM_3
            '~' => (0xC0, true),
            '[' => (0xDB, false), // VK_OEM_4
            '{' => (0xDB, true),
            '\\' => (0xDC, false), // VK_OEM_5
            '|' => (0xDC, true),
            ']' => (0xDD, false), // VK_OEM_6
            '}' => (0xDD, true),
            '\'' => (0xDE, false), // VK_OEM_7
            '"' => (0xDE, true),
            '!' => (0x31, true),
            '@' => (0x32, true),
            '#' => (0x33, true),
            '$' => (0x34, true),
            '%' => (0x35, true),
            '^' => (0x36, true),
            '&' => (0x37, true),
            '*' => (0x38, true),
            '(' => (0x39, true),
            ')' => (0x30, true),
            _ => return None,
        });
    }

    Some((
        match key {
            "SPACE" => 0x20,
            "ENTER" => 0x0D,
            "TAB" | "BACKTAB" => 0x09,
            "BACKSPACE" => 0x08,
            "DELETE" => 0x2E,
            "INSERT" => 0x2D,
            "HOME" => 0x24,
            "END" => 0x23,
            "PAGE UP" => 0x21,
            "PAGE DOWN" => 0x22,
            "UP" => 0x26,
            "DOWN" => 0x28,
            "LEFT" => 0x25,
            "RIGHT" => 0x27,
            "CAPS LOCK" => 0x14,
            "SCROLL LOCK" => 0x91,
            "PAUSE" => 0x13,
            "SYSREQ" => 0x2C,
            "STOP" => 0xB1,
            "MENU" => 0x5D,
            "BACK" => 0xA6,
            _ => return None,
        },
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_qpc_to_the_wgc_100ns_clock_and_backdates_message_age() {
        // At 10 MHz, a 1-second QPC value is 10,000,000 100-ns units.
        assert_eq!(
            qpc_timestamp_at_message_100ns(10_000_000, 10_000_000, 250),
            Some(7_500_000)
        );
    }

    #[test]
    fn rejects_invalid_qpc_frequency_and_negative_message_time() {
        assert_eq!(qpc_timestamp_at_message_100ns(1, 0, 0), None);
        assert_eq!(qpc_timestamp_at_message_100ns(1, 10_000_000, 1), None);
    }

    #[test]
    fn parses_default_function_key_without_modifiers() {
        let (key, modifiers) = parse_hotkey("F8").unwrap();
        assert_eq!(key, 0x77);
        assert_eq!(modifiers, MOD_NOREPEAT);
    }

    #[test]
    fn parses_modifier_chord_and_named_navigation_key() {
        let (key, modifiers) = parse_hotkey("CTRL + ALT + SHIFT + PAGE UP").unwrap();
        assert_eq!(key, 0x21);
        assert_eq!(modifiers, MOD_NOREPEAT | MOD_CONTROL | MOD_ALT | MOD_SHIFT);
    }

    #[test]
    fn backtab_includes_shift_modifier() {
        let (key, modifiers) = parse_hotkey("BACKTAB").unwrap();
        assert_eq!(key, 0x09);
        assert_eq!(modifiers, MOD_NOREPEAT | MOD_SHIFT);
    }

    #[test]
    fn shifted_punctuation_registers_the_base_key_with_shift() {
        let (key, modifiers) = parse_hotkey("CTRL + !").unwrap();
        assert_eq!(key, 0x31);
        assert_eq!(modifiers, MOD_NOREPEAT | MOD_CONTROL | MOD_SHIFT);
    }

    #[test]
    fn rejects_unknown_and_duplicate_modifiers() {
        assert!(parse_hotkey("CTRL + CTRL + F8").is_err());
        assert!(parse_hotkey("ALT + F25").is_err());
    }
}
