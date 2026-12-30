//! The report of a problem.
//!
//! It describes this PC and what went wrong since clipzy started, all taken from
//! the log. Nothing is sent: GitHub opens with the text already written, and the
//! person decides. Folders, user names and audio devices are left out, because
//! everyone can read it there.

use std::fs;

use slint::ComponentHandle;

use crate::{AppWindow, hardware_diagnostics, log_file, settings::Settings, windows_shell};

/// `log` is the field of `.github/ISSUE_TEMPLATE/problem.yml` for the details.
const NEW_ISSUE: &str = "https://github.com/f1oRi14/clipzy/issues/new?template=problem.yml&log=";
/// Windows does not open longer addresses.
const LONGEST_ADDRESS: usize = 2_000;
const MOST_WARNINGS: usize = 8;
const LONGEST_WARNING: usize = 220;

pub fn connect(ui: &AppWindow, settings: Settings) {
    let weak = ui.as_weak();
    ui.on_report_requested(move || {
        let settings = settings.describe();
        let weak = weak.clone();
        // The log can have 20 MB.
        std::thread::spawn(move || {
            let text = write_report(&read_log(), &settings, &private_names());
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_report_text(text.into());
                ui.set_report_open(true);
            });
        });
    });
    let weak = ui.as_weak();
    ui.on_open_report_page(move || {
        let Some(ui) = weak.upgrade() else { return };
        let address = issue_address(&ui.get_report_text());
        if let Err(error) = windows_shell::open_page(&address) {
            tracing::warn!(%error, "Could not open the page to report a problem");
        }
    });
}

fn read_log() -> String {
    ["clipzy.old.log", "clipzy.log"]
        .iter()
        .filter_map(|name| fs::read(log_file::folder().join(name)).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}

fn private_names() -> Vec<String> {
    ["USERNAME", "COMPUTERNAME"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .collect()
}

fn write_report(log: &str, settings: &str, private_names: &[String]) -> String {
    let lines = lines_since_start(log);
    let last = |message: &str| lines.iter().rfind(|line| line.contains(message)).copied();
    let value = |message, name| last(message).and_then(|line| field(line, name));

    let card = value("Capturing with this graphics card", "adapter_name").unwrap_or("unknown");
    let encoder = value("Encoder ready", "backend").map_or("not running", encoder_name);
    let mut report = format!(
        "clipzy {}\n{}\nGraphics card: {card}\nEncoder: {encoder}\nSettings: {settings}\n",
        env!("CARGO_PKG_VERSION"),
        hardware_diagnostics::windows_version(),
    );
    if let Some(status) = last(" Capture status ") {
        let number = |name| field(status, name).unwrap_or("?");
        let rate: f64 = number("encoder_recent_accepted_rate_fps")
            .parse()
            .unwrap_or(0.0);
        report.push_str(&format!(
            "Capture: {}, {}x{}, {rate:.0} FPS\nImages: {} received, {} missed, {} discarded\n",
            number("capture_method"),
            number("width"),
            number("height"),
            number("frame_number"),
            number("screen_updates_missed"),
            number("capture_frames_discarded"),
        ));
    }
    let warnings = warnings(&lines, private_names);
    if warnings.is_empty() {
        report.push_str("No warnings");
    } else {
        report.push_str("Warnings, newest first:\n");
        report.push_str(&warnings.join("\n"));
    }
    report
}

/// The lines of this run. Opening clipzy again while it is open also writes a
/// start, but not a new run.
fn lines_since_start(log: &str) -> Vec<&str> {
    let lines: Vec<&str> = log.lines().collect();
    let mut end = lines.len();
    for start in (0..lines.len()).rev() {
        if !lines[start].contains(" clipzy: clipzy started ") {
            continue;
        }
        let second_launch = lines[start..end]
            .iter()
            .any(|line| line.contains(" clipzy: clipzy is already running"));
        if !second_launch {
            return lines[start..].to_vec();
        }
        end = start;
    }
    lines
}

/// Where the next ` name=` begins, or the end of the text.
fn next_field(text: &str) -> usize {
    text.match_indices('=')
        .find_map(|(equals, _)| {
            let space = text[..equals].rfind(' ')?;
            let name = &text[space + 1..equals];
            let is_name =
                |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
            (!name.is_empty() && name.bytes().all(is_name)).then_some(space)
        })
        .unwrap_or(text.len())
}

fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let name = format!(" {name}=");
    let value = &line[line.find(&name)? + name.len()..];
    Some(value[..next_field(value)].trim().trim_matches('"'))
}

/// `Asynchronous … MFT — NVIDIA H.264 Encoder MFT (NVIDIA); NV12 input …`
fn encoder_name(backend: &str) -> &str {
    let name = backend.split(';').next().unwrap_or(backend);
    name.split(" — ").last().unwrap_or(name)
}

/// The different warnings and errors, newest first, and how often each came.
fn warnings(lines: &[&str], private_names: &[String]) -> Vec<String> {
    let mut found: Vec<(String, String, u32)> = Vec::new();
    for line in lines.iter().rev() {
        let Some((level, rest)) = [" WARN ", " ERROR "]
            .iter()
            .find_map(|level| Some((level.trim(), line.split_once(level)?.1)))
        else {
            continue;
        };
        // The name of the thread comes before the module.
        let Some((origin, message)) = rest.split_once(": ") else {
            continue;
        };
        let module = origin.rsplit("::").next().unwrap_or(origin).trim();
        let text = hide_private(&format!("{level} {module}: {message}"), private_names);
        let kind: String = text.chars().filter(|c| !c.is_ascii_digit()).collect();
        match found.iter_mut().find(|(known, ..)| *known == kind) {
            Some((_, _, count)) => *count += 1,
            None => found.push((kind, text, 1)),
        }
    }
    found.truncate(MOST_WARNINGS);
    found
        .into_iter()
        .map(|(_, text, count)| {
            let short: String = text.chars().take(LONGEST_WARNING).collect();
            format!("{count}x {short}")
        })
        .collect()
}

/// Removes paths up to the next field, since they can contain spaces, the fields
/// that name an audio device, and `private_names`.
fn hide_private(text: &str, private_names: &[String]) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = path_start(rest) {
        result.push_str(&rest[..start]);
        result.push_str("<path>");
        rest = &rest[start..];
        rest = &rest[next_field(rest)..];
    }
    result.push_str(rest);

    for name in [" device=", " device_id=", " name="] {
        if let Some(start) = result.find(name).map(|start| start + name.len()) {
            let end = start + next_field(&result[start..]);
            result.replace_range(start..end, "<hidden>");
        }
    }
    for name in private_names.iter().filter(|name| name.len() > 2) {
        let name = name.to_ascii_lowercase();
        while let Some(start) = result.to_ascii_lowercase().find(&name) {
            result.replace_range(start..start + name.len(), "<name>");
            if "<name>".contains(&name) {
                break;
            }
        }
    }
    result
}

/// Finds `C:\` or `\\server`.
fn path_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len()).find(|&index| {
        let previous_is_letter = index > 0 && bytes[index - 1].is_ascii_alphanumeric();
        match &bytes[index..] {
            [drive, b':', b'\\' | b'/', ..] => drive.is_ascii_alphabetic() && !previous_is_letter,
            [b'\\', b'\\', ..] => true,
            _ => false,
        }
    })
}

/// Leaves out the oldest warnings if the address would be too long.
fn issue_address(report: &str) -> String {
    let mut lines: Vec<&str> = report.lines().collect();
    loop {
        let address = format!("{NEW_ISSUE}{}", percent_encode(&lines.join("\n")));
        if address.len() <= LONGEST_ADDRESS || lines.pop().is_none() {
            return address;
        }
    }
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = r#"2026-12-29T18:00:00.000000Z  INFO main clipzy: clipzy started version="1.0.0" windows=Windows 11
2026-12-29T18:00:01.000000Z  WARN main clipzy::old: From another run
2026-12-29T19:00:00.000000Z  INFO main clipzy: clipzy started version="1.1.0" windows=Windows 11
2026-12-29T19:00:01.000000Z  INFO ThreadId(12) clipzy::capture: Capturing with this graphics card adapter_name=NVIDIA GeForce RTX 2060 adapter_vendor="NVIDIA"
2026-12-29T19:00:02.000000Z  INFO ThreadId(12) clipzy::capture: Encoder ready backend=Asynchronous Media Foundation hardware H.264 MFT — NVIDIA H.264 Encoder MFT (NVIDIA); NV12 input hardware=true
2026-12-29T19:00:03.000000Z  WARN clipzy-audio-system-feed clipzy::audio_capture: Windows reported a gap in the audio source="PC AUDIO" qpc_100ns=111
2026-12-29T19:00:04.000000Z ERROR clipzy-replay-save clipzy::replay_save: The clip could not be saved path=C:\Users\Ana Paz\My clips\a b.mp4 problem=Some(DiskFull) error=chosen folder: D:\Ana\x: full
2026-12-29T19:00:05.000000Z  WARN main clipzy: ANA opened device=AirPods de Ana Paz source="MICROPHONE"
2026-12-29T19:00:06.000000Z  INFO main clipzy: clipzy started version="1.1.0" windows=Windows 11
2026-12-29T19:00:06.100000Z  INFO main clipzy: clipzy is already running
2026-12-29T19:00:07.000000Z  WARN clipzy-audio-system-feed clipzy::audio_capture: Windows reported a gap in the audio source="PC AUDIO" qpc_100ns=222
2026-12-29T19:00:08.000000Z  INFO ThreadId(12) clipzy::capture: Capture status frame_number=600 width=1920 height=1080 capture_method="Windows Graphics Capture" screen_updates_missed=3 capture_frames_discarded=1 encoder_recent_accepted_rate_fps=59.97
"#;

    #[test]
    fn the_report_describes_this_run_without_private_data() {
        let report = write_report(LOG, "1080p", &["Ana Paz".to_owned(), "Ana".to_owned()]);
        println!("{report}");
        for expected in [
            "Graphics card: NVIDIA GeForce RTX 2060\n",
            "Encoder: NVIDIA H.264 Encoder MFT (NVIDIA)\n",
            "Settings: 1080p\n",
            "Capture: Windows Graphics Capture, 1920x1080, 60 FPS\n",
            "Images: 600 received, 3 missed, 1 discarded\n",
            "2x WARN audio_capture: Windows reported a gap in the audio source=\"PC AUDIO\" qpc_100ns=222",
            "1x ERROR replay_save: The clip could not be saved path=<path> problem=Some(DiskFull) error=chosen folder: <path>",
            "device=<hidden> source=\"MICROPHONE\"",
        ] {
            assert!(report.contains(expected), "{expected}");
        }
        let lower = report.to_lowercase();
        for private in [
            "ana ",
            "ana\n",
            "paz",
            "users",
            "airpods",
            "clips",
            "another run",
        ] {
            assert!(!lower.contains(private), "{private}");
        }
    }

    #[test]
    fn a_log_without_a_start_still_gives_a_report() {
        let report = write_report("", "1080p", &[]);
        assert!(report.contains("Graphics card: unknown") && report.ends_with("No warnings"));
    }

    #[test]
    fn the_address_is_encoded_and_never_too_long() {
        let address = issue_address("clipzy 1\nA & B: 100% ñ");
        assert_eq!(
            address,
            format!("{NEW_ISSUE}clipzy%201%0AA%20%26%20B%3A%20100%25%20%C3%B1")
        );
        let long = format!("first line\n{}", "a warning with spaces\n".repeat(300));
        let address = issue_address(&long);
        assert!(address.len() <= LONGEST_ADDRESS && address.contains("first%20line"));
    }
}
