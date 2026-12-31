#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(not(windows))]
compile_error!("clipzy only runs on Windows");

use std::{cell::RefCell, error::Error, rc::Rc, time::Duration};

use clipzy_core::{AppConfig, ConfigStore};
use slint::{ComponentHandle, Timer, TimerMode};

mod audio_capture;
mod audio_devices;
mod capture;
mod clip_folder;
#[cfg(test)]
mod disk_full_tests;
mod encoded_segment;
mod global_hotkey;
mod gpu_scaler;
mod gpu_timing;
mod h264_sps;
mod hardware_diagnostics;
mod http;
mod log_file;
mod mft_encoder;
mod monitors;
mod mp4_edit_list;
mod notification;
mod nv12_buffer;
mod nv12_shader;
mod pointer_overlay;
mod process_usage;
mod remux;
mod replay_save;
mod report;
mod runtime;
mod screen_duplication;
mod settings;
mod thread_priority;
mod updates;
mod windows_shell;

use capture::CapturePowerEvent;
use notification::Notifier;
use runtime::{PowerEvents, Runtime};
use settings::Settings;
use windows_shell::{InstanceRole, SingleInstance, TrayCommand, TrayIcon};

slint::include_modules!();

/// Shown in the About card.
const CREATOR_NAME: &str = "fiori";

/// Settings > Privacy & security > Screenshot borders.
const CAPTURE_BORDER_SETTINGS_URI: &str = "ms-settings:privacy-graphicscapturewithoutborder";
/// How long the menu shortcut keeps watching for the permission.
const CAPTURE_BORDER_WATCH_TIME: Duration = Duration::from_secs(300);
/// How often an unavailable clips folder is checked again.
const FOLDER_CHECK_INTERVAL: Duration = Duration::from_secs(5);

fn main() -> Result<(), Box<dyn Error>> {
    log_file::start();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        windows = %hardware_diagnostics::windows_version(),
        packaged = capture::has_package_identity(),
        "clipzy started"
    );
    if has_argument("--compatibility-report") {
        return show_compatibility_report();
    }

    updates::wait_for_old_version();
    // The Windows startup entry opens clipzy straight into the tray.
    let start_minimized = has_argument(windows_shell::MINIMIZED_ARGUMENT);
    let single_instance = match windows_shell::acquire_single_instance(!start_minimized) {
        Ok(InstanceRole::Primary(instance)) => Some(instance),
        Ok(InstanceRole::Secondary) => {
            tracing::info!("clipzy is already running");
            return Ok(());
        }
        Err(error) => {
            tracing::warn!("Could not check for another clipzy: {error}");
            None
        }
    };
    std::thread::spawn(|| {
        updates::remove_leftovers();
        remove_abandoned_replays();
    });

    let (store, config) = load_settings()?;
    let ui = AppWindow::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_creator_name(CREATOR_NAME.into());
    let notifier = Notifier::start(
        config.clip_notification,
        config.notification_place,
        config.clip_sound_percent,
    );
    let settings = Settings::new(&ui, config.clone(), store);
    check_capture_border(&ui);
    capture::set_yellow_border_fix(config.yellow_border_fix);
    monitors::choose(config.monitor_id.clone());

    let (save_sender, save_worker) = replay_save::start_worker(ui.as_weak(), notifier.clone(), {
        let settings = settings.clone();
        move || settings.check_folder()
    })?;
    let runtime = Runtime::start(&ui, &config, settings.clone(), save_sender);
    let runtime = Rc::new(RefCell::new(runtime));
    let power_events = runtime.borrow().power_events();
    settings.connect_notifications(notifier);
    settings.connect({
        let runtime = Rc::clone(&runtime);
        move |next, previous| runtime.borrow_mut().apply(next, previous)
    });
    connect_monitors(&ui, settings.clone(), power_events.clone());
    connect_border_shortcut(&ui, power_events.clone());
    connect_border_fix(&ui, settings.clone(), power_events.clone());
    report::connect(&ui, settings.clone());

    updates::start(&ui, settings.clone());
    settings.check_folder();
    let _timers = [
        watch_clips_folder(&ui, settings.clone()),
        report_resource_usage(),
    ];
    let tray = start_tray(&ui, power_events);
    show_window_on_second_launch(&ui, single_instance.as_ref());

    // Closing the window hides clipzy in the tray, where it keeps recording.
    let has_tray = tray.is_some();
    ui.window().on_close_requested(move || {
        if !(has_tray && settings.close_to_tray()) {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    });
    if !(start_minimized && has_tray) {
        ui.show()?;
    }
    // Unlike `run`, this does not end when the window is hidden.
    let result = slint::run_event_loop_until_quit();
    let _ = ui.hide();

    runtime.borrow_mut().stop_hotkey();
    // Windows leaves a ghost icon if the process ends before this.
    drop(tray);
    drop(ui);
    // The worker ends when the last sender is gone, after the pending clips.
    drop(runtime);
    if save_worker.join().is_err() {
        tracing::error!("The save worker panicked");
    }
    tracing::info!("clipzy closed");
    Ok(result?)
}

fn has_argument(name: &str) -> bool {
    std::env::args().any(|argument| argument == name)
}

fn show_compatibility_report() -> Result<(), Box<dyn Error>> {
    let dialog = rfd::MessageDialog::new().set_title("clipzy. — Hardware report");
    let report = match mft_encoder::encoder_inventory_report() {
        Ok(report) => report,
        Err(error) => {
            tracing::error!("The hardware report failed: {error}");
            dialog
                .set_level(rfd::MessageLevel::Error)
                .set_description(&error)
                .show();
            return Err(error.into());
        }
    };
    let path = log_file::folder().join("hardware-compatibility-report.txt");
    let text = match std::fs::write(&path, &report) {
        Ok(()) => format!("Saved to:\n{}\n\n{report}", path.display()),
        Err(error) => {
            tracing::warn!(%error, "Could not save the hardware report");
            report
        }
    };
    dialog.set_description(text).show();
    Ok(())
}

/// Deletes the video that a crashed or interrupted clipzy left on disk.
fn remove_abandoned_replays() {
    let (sessions, bytes) =
        clipzy_core::remove_abandoned_sessions(windows_shell::is_process_running);
    if sessions > 0 {
        tracing::info!(sessions, bytes, "Removed abandoned replays");
    }
}

fn load_settings() -> Result<(ConfigStore, AppConfig), Box<dyn Error>> {
    let store = ConfigStore::discover()?;
    let loaded = store.load_with_recovery()?;
    if let Some(recovery) = loaded.recovery {
        tracing::warn!(
            copy = %recovery.preserved_path.display(),
            reason = %recovery.reason,
            "settings.json was not usable; clipzy kept a copy and starts with the defaults"
        );
    }
    if loaded.config.start_with_windows {
        // The program may have moved since the entry was written.
        std::thread::spawn(|| {
            if let Err(error) = windows_shell::set_start_with_windows(true) {
                tracing::warn!("Could not refresh the start-with-Windows entry: {error}");
            }
        });
    }
    Ok((store, loaded.config))
}

/// Offers the menu shortcut if Windows draws the border and lets it be removed.
fn check_capture_border(ui: &AppWindow) {
    let allowed = capture::request_borderless_access().unwrap_or_else(|error| {
        tracing::warn!("Could not ask Windows to hide the capture border: {error}");
        false
    });
    let can_be_hidden = capture::capture_border_can_be_hidden();
    ui.set_capture_border_blocked(!allowed && can_be_hidden);
    ui.set_capture_border_options(can_be_hidden);
}

/// Capture starts again with the other method and keeps the replay.
fn connect_border_fix(ui: &AppWindow, settings: Settings, power_events: PowerEvents) {
    ui.on_yellow_border_fix_toggled(move |enabled| {
        tracing::info!(enabled, "Yellow border fix");
        settings.save_yellow_border_fix(enabled);
        capture::set_yellow_border_fix(enabled);
        power_events.send(CapturePowerEvent::BorderFixChanged);
    });
}

/// The choice applies at once, like everything in the menu.
fn connect_monitors(ui: &AppWindow, settings: Settings, power_events: PowerEvents) {
    let weak = ui.as_weak();
    ui.on_monitors_requested(move || {
        if let Some(ui) = weak.upgrade() {
            show_monitors(&ui);
        }
    });
    let weak = ui.as_weak();
    ui.on_monitor_chosen(move |id| {
        settings.save_monitor(id.as_str());
        if monitors::choose(Some(id.into())) {
            power_events.send(CapturePowerEvent::MonitorChosen);
        }
        if let Some(ui) = weak.upgrade() {
            show_monitors(&ui);
        }
    });
}

/// Draws them like Windows does in its settings.
fn show_monitors(ui: &AppWindow) {
    let monitors = monitors::connected();
    let recorded = monitors::recorded().map(|monitor| monitor.id);
    let areas: Vec<_> = monitors.iter().map(|monitor| monitor.area).collect();
    let places = monitors::drawing(&areas, ui.get_monitors_width(), ui.get_monitors_height());
    let drawn = monitors.iter().zip(places).map(|(monitor, place)| {
        let [x, y, width, height] = place;
        let area = monitor.area;
        MonitorBox {
            id: (&monitor.id).into(),
            name: monitor
                .name()
                .unwrap_or_else(|| "Monitor".to_owned())
                .into(),
            size: format!("{} x {}", area.right - area.left, area.bottom - area.top).into(),
            is_main: monitor.is_main,
            recorded: Some(&monitor.id) == recorded.as_ref(),
            x,
            y,
            width,
            height,
        }
    });
    let drawn: Vec<MonitorBox> = drawn.collect();
    ui.set_monitors(slint::ModelRc::new(slint::VecModel::from(drawn)));
}

/// The border is a Windows privacy choice. clipzy only opens the page that
/// controls it, and restarts capture once the person allows it.
fn connect_border_shortcut(ui: &AppWindow, power_events: PowerEvents) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WATCHING: AtomicBool = AtomicBool::new(false);

    let weak = ui.as_weak();
    ui.on_open_capture_border_settings(move || {
        let opened = std::process::Command::new("explorer")
            .arg(CAPTURE_BORDER_SETTINGS_URI)
            .spawn();
        if let Err(error) = opened {
            tracing::warn!(%error, "Could not open the capture border settings");
        }
        if WATCHING.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = weak.clone();
        let power_events = power_events.clone();
        std::thread::spawn(move || {
            let allowed = capture::wait_for_borderless_access(CAPTURE_BORDER_WATCH_TIME);
            WATCHING.store(false, Ordering::Release);
            if allowed {
                tracing::info!("The capture border can be hidden now");
                power_events.send(CapturePowerEvent::BorderAllowed);
                let _ = weak.upgrade_in_event_loop(|ui| ui.set_capture_border_blocked(false));
            }
        });
    });
}

/// While the folder warning shows, keeps checking so that it goes away once the
/// drive is back.
fn watch_clips_folder(ui: &AppWindow, settings: Settings) -> Timer {
    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, FOLDER_CHECK_INTERVAL, move || {
        if weak
            .upgrade()
            .is_some_and(|ui| ui.get_save_directory_unavailable())
        {
            settings.check_folder();
        }
    });
    timer
}

fn report_resource_usage() -> Timer {
    let mut reporter = process_usage::UsageReporter::new();
    reporter.report();
    let timer = Timer::default();
    timer.start(
        TimerMode::Repeated,
        process_usage::REPORT_INTERVAL,
        move || reporter.report(),
    );
    timer
}

fn start_tray(ui: &AppWindow, power_events: PowerEvents) -> Option<TrayIcon> {
    let weak = ui.as_weak();
    let tray = TrayIcon::start(move |command| match command {
        TrayCommand::Open => show_window(&weak),
        TrayCommand::Quit => {
            let _ = slint::quit_event_loop();
        }
        TrayCommand::SystemSuspend => power_events.send(CapturePowerEvent::Suspend),
        TrayCommand::SystemResume => power_events.send(CapturePowerEvent::Resume),
        TrayCommand::DisplayChanged => power_events.send(CapturePowerEvent::DisplayChanged),
    });
    tray.inspect_err(|error| tracing::warn!("There is no tray icon: {error}"))
        .ok()
}

fn show_window_on_second_launch(ui: &AppWindow, instance: Option<&SingleInstance>) {
    if let Some(instance) = instance {
        let weak = ui.as_weak();
        instance.watch_for_second_launch(move || show_window(&weak));
    }
}

/// Can be called from any thread.
fn show_window(weak: &slint::Weak<AppWindow>) {
    let _ = weak.upgrade_in_event_loop(|ui| {
        if let Err(error) = ui.show() {
            tracing::warn!("Could not show the window: {error}");
        }
    });
}
