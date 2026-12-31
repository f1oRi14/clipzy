//! Connects the controls of the window to the configuration.
//!
//! Controls edit a draft. It reaches the running program and `settings.json`
//! only through APPLY SETTINGS, except the switches of the menu, which apply
//! at once, and the first audio devices, which are kept as they are.

use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use clipzy_core::{AppConfig, ConfigStore, FrameRate, NotificationPlace, Resolution};
use parking_lot::Mutex;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    AppWindow, AudioMenu,
    audio_devices::{self, AudioDevice, AudioSource, DeviceList},
    capture::capture_options_changed,
    clip_folder,
    notification::{Notice, Notifier},
    replay_save::publish_status,
    windows_shell,
};

const RESOLUTIONS: [(&str, Resolution); 3] = [
    ("480P", Resolution::P480),
    ("720P", Resolution::P720),
    ("1080P", Resolution::P1080),
];
const FRAME_RATES: [(&str, FrameRate); 2] =
    [("30 FPS", FrameRate::Fps30), ("60 FPS", FrameRate::Fps60)];

#[derive(Clone)]
pub struct Settings {
    ui: slint::Weak<AppWindow>,
    draft: Arc<Mutex<AppConfig>>,
    applied: Arc<Mutex<AppConfig>>,
    store: ConfigStore,
    /// What the open list of audio devices shows.
    audio_entries: Arc<Mutex<Vec<AudioEntry>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioEntry {
    label: String,
    /// What goes to the settings.
    id: Option<String>,
    /// The device that records if this entry is chosen.
    device: Option<String>,
}

impl Settings {
    pub fn new(ui: &AppWindow, config: AppConfig, store: ConfigStore) -> Self {
        ui.set_replay_seconds(i32::from(snap_clip_seconds(i32::from(config.clip_seconds))));
        ui.set_resolution_index(index_of(&RESOLUTIONS, config.resolution));
        ui.set_fps_index(index_of(&FRAME_RATES, config.frame_rate));
        ui.set_system_volume(f32::from(config.system_audio_volume_percent));
        ui.set_microphone_volume(f32::from(config.microphone_volume_percent));
        ui.set_save_directory(config.save_directory.display().to_string().into());
        ui.set_hotkey(config.hotkey.clone().into());
        ui.set_start_with_windows(config.start_with_windows);
        ui.set_check_for_updates(config.check_for_updates);
        ui.set_close_to_tray(config.close_to_tray);
        ui.set_yellow_border_fix(config.yellow_border_fix);
        ui.set_clip_notification(config.clip_notification);
        ui.set_clip_sound(f32::from(config.clip_sound_percent));
        ui.set_notification_place(place_index(config.notification_place));
        ui.set_pending_changes(false);
        ui.set_settings_status("SETTINGS UP TO DATE".into());
        Self {
            ui: ui.as_weak(),
            draft: Arc::new(Mutex::new(config.clone())),
            applied: Arc::new(Mutex::new(config)),
            store,
            audio_entries: Arc::default(),
        }
    }

    pub fn close_to_tray(&self) -> bool {
        self.applied.lock().close_to_tray
    }

    /// The settings that matter in the report of a problem.
    pub fn describe(&self) -> String {
        let config = self.applied.lock();
        format!(
            "{}, {} FPS, {} s, yellow border fix {}",
            config.resolution.label(),
            config.frame_rate.value(),
            config.clip_seconds,
            if config.yellow_border_fix {
                "on"
            } else {
                "off"
            },
        )
    }

    /// `apply_to_runtime` receives the new and the previous configuration.
    pub fn connect(
        &self,
        apply_to_runtime: impl Fn(&AppConfig, &AppConfig) -> Result<(), String> + 'static,
    ) {
        let Some(ui) = self.ui.upgrade() else { return };

        ui.on_replay_seconds_released(self.edit(|ui, config, value| {
            config.clip_seconds = snap_clip_seconds(value);
            ui.set_replay_seconds(i32::from(config.clip_seconds));
        }));
        ui.on_resolution_selected(self.edit(|ui, config, label: slint::SharedString| {
            config.resolution = find(&RESOLUTIONS, &label).unwrap_or(config.resolution);
            ui.set_resolution_index(index_of(&RESOLUTIONS, config.resolution));
        }));
        ui.on_fps_selected(self.edit(|ui, config, label: slint::SharedString| {
            config.frame_rate = find(&FRAME_RATES, &label).unwrap_or(config.frame_rate);
            ui.set_fps_index(index_of(&FRAME_RATES, config.frame_rate));
        }));
        ui.on_system_volume_released(self.edit(|_, config, value| {
            config.system_audio_volume_percent = volume_percent(value);
        }));
        ui.on_microphone_volume_released(self.edit(|_, config, value| {
            config.microphone_volume_percent = volume_percent(value);
        }));
        ui.on_hotkey_captured(self.edit(|_, config, label: slint::SharedString| {
            config.hotkey = label.into();
        }));

        let settings = self.clone();
        ui.on_audio_menu_requested(move |menu| settings.open_audio_menu(menu));
        let settings = self.clone();
        ui.on_audio_device_selected(move |menu, index| settings.select_audio_device(menu, index));

        let settings = self.clone();
        ui.on_choose_save_directory(move || settings.choose_folder());
        let settings = self.clone();
        ui.on_open_clips_folder(move || settings.open_folder());
        let settings = self.clone();
        ui.on_close_to_tray_toggled(move |enabled| {
            settings.save_now(|config| config.close_to_tray = enabled);
            settings.with_ui(|ui| ui.set_close_to_tray(enabled));
        });
        let settings = self.clone();
        ui.on_start_with_windows_toggled(move |enabled| settings.start_with_windows(enabled));
        let settings = self.clone();
        ui.on_apply_settings(move || settings.apply(&apply_to_runtime));
    }

    /// The changes are silent. TEST shows and plays the result.
    pub fn connect_notifications(&self, notifier: Notifier) {
        let Some(ui) = self.ui.upgrade() else { return };
        let settings = self.clone();
        ui.on_clip_notification_toggled({
            let notifier = notifier.clone();
            move |enabled| {
                settings.save_now(|config| config.clip_notification = enabled);
                settings.with_ui(|ui| ui.set_clip_notification(enabled));
                notifier.set_visible(enabled);
            }
        });
        let settings = self.clone();
        ui.on_notification_place_chosen({
            let notifier = notifier.clone();
            move |index| {
                let place = usize::try_from(index)
                    .ok()
                    .and_then(|index| NotificationPlace::ALL.get(index).copied())
                    .unwrap_or_default();
                settings.save_now(|config| config.notification_place = place);
                settings.with_ui(|ui| ui.set_notification_place(place_index(place)));
                notifier.set_place(place);
            }
        });
        let settings = self.clone();
        ui.on_clip_sound_released({
            let notifier = notifier.clone();
            move |value| {
                let percent = volume_percent(value);
                settings.save_now(|config| config.clip_sound_percent = percent);
                settings.with_ui(|ui| ui.set_clip_sound(f32::from(percent)));
                notifier.set_volume(percent);
            }
        });
        ui.on_clip_alert_tested(move || notifier.notify(Notice::Example));
    }

    /// Updates the warning next to the clips folder. A disconnected network
    /// drive can take many seconds to answer, so this runs on its own thread.
    pub fn check_folder(&self) {
        static CHECKING: AtomicBool = AtomicBool::new(false);
        if CHECKING.swap(true, Ordering::AcqRel) {
            return;
        }
        let settings = self.clone();
        std::thread::spawn(move || {
            let unavailable = loop {
                let folder = settings.draft.lock().save_directory.clone();
                let unavailable = !clip_folder::is_available(&folder);
                // Another folder may have been chosen in the meantime.
                if settings.draft.lock().save_directory == folder {
                    break unavailable;
                }
            };
            CHECKING.store(false, Ordering::Release);
            let _ = settings.ui.upgrade_in_event_loop(move |ui| {
                if ui.get_save_directory_unavailable() != unavailable {
                    tracing::info!(unavailable, "The clips folder changed");
                    ui.set_save_directory_unavailable(unavailable);
                }
            });
        });
    }

    fn with_ui(&self, action: impl FnOnce(AppWindow)) {
        if let Some(ui) = self.ui.upgrade() {
            action(ui);
        }
    }

    fn show_status(&self, status: &str) {
        self.with_ui(|ui| ui.set_settings_status(status.into()));
    }

    fn show_pending_changes(&self) {
        let pending = *self.draft.lock() != *self.applied.lock();
        self.with_ui(|ui| ui.set_pending_changes(pending));
        self.show_status(if pending {
            "PENDING CHANGES"
        } else {
            "SETTINGS UP TO DATE"
        });
    }

    /// Callback of a control that changes the draft.
    fn edit<T>(
        &self,
        change: impl Fn(&AppWindow, &mut AppConfig, T) + 'static,
    ) -> impl Fn(T) + 'static {
        let settings = self.clone();
        move |value| {
            settings.with_ui(|ui| change(&ui, &mut settings.draft.lock(), value));
            settings.show_pending_changes();
        }
    }

    fn save_now(&self, change: impl Fn(&mut AppConfig)) {
        change(&mut self.draft.lock());
        let applied = {
            let mut applied = self.applied.lock();
            change(&mut applied);
            applied.clone()
        };
        if let Err(error) = self.store.save(&applied) {
            tracing::error!("Could not save settings.json: {error}");
        }
    }

    pub fn checks_for_updates(&self) -> bool {
        self.applied.lock().check_for_updates
    }

    pub fn save_check_for_updates(&self, enabled: bool) {
        self.save_now(|config| config.check_for_updates = enabled);
        self.with_ui(|ui| ui.set_check_for_updates(enabled));
    }

    /// Whether the window did not open yet to offer this version.
    pub fn is_new_offer(&self, version: &str) -> bool {
        self.applied.lock().offered_version.as_deref() != Some(version)
    }

    pub fn save_offer(&self, version: &str) {
        self.save_now(|config| config.offered_version = Some(version.to_owned()));
    }

    pub fn save_monitor(&self, id: &str) {
        self.save_now(|config| config.monitor_id = Some(id.to_owned()));
    }

    pub fn save_yellow_border_fix(&self, enabled: bool) {
        self.save_now(|config| config.yellow_border_fix = enabled);
        self.with_ui(|ui| ui.set_yellow_border_fix(enabled));
    }

    fn start_with_windows(&self, enabled: bool) {
        if let Err(error) = windows_shell::set_start_with_windows(enabled) {
            tracing::error!("Could not update the start-with-Windows entry: {error}");
            self.with_ui(|ui| ui.set_start_with_windows(!enabled));
            self.show_status("STARTUP SETTING FAILED");
            return;
        }
        self.save_now(|config| config.start_with_windows = enabled);
        self.with_ui(|ui| ui.set_start_with_windows(enabled));
    }

    /// Shows the device that a source records now. The first one is saved: from
    /// then on only the user changes it.
    pub fn audio_device_opened(&self, source: AudioSource, device: Option<AudioDevice>) {
        let name = device.as_ref().map(|device| device.name.as_str());
        self.with_ui(|ui| show_audio_device(&ui, source, name));
        if let Some(device) = device
            && source.chosen(&self.applied.lock()).is_none()
        {
            self.save_now(|config| {
                if source.chosen(config).is_none() {
                    source.choose(config, Some(device.id.clone()));
                }
            });
        }
    }

    /// Some drivers take a while to answer, so the list is read on another thread.
    fn open_audio_menu(&self, menu: AudioMenu) {
        let Some(source) = audio_source(menu) else {
            return;
        };
        let settings = self.clone();
        std::thread::spawn(move || {
            let list = audio_devices::list(source).unwrap_or_else(|error| {
                tracing::warn!("{error}");
                DeviceList::default()
            });
            let _ = settings.ui.clone().upgrade_in_event_loop(move |ui| {
                let chosen = source.chosen(&settings.draft.lock()).clone();
                let entries = audio_entries(list, chosen.as_deref());
                let selected = entries.iter().position(|entry| entry.id == chosen);
                let labels: Vec<SharedString> =
                    entries.iter().map(|entry| (&entry.label).into()).collect();
                *settings.audio_entries.lock() = entries;
                ui.set_audio_devices(ModelRc::new(VecModel::from(labels)));
                ui.set_audio_device_index(selected.map_or(-1, |index| index as i32));
                ui.set_audio_menu(menu);
            });
        });
    }

    fn select_audio_device(&self, menu: AudioMenu, index: i32) {
        let entry = usize::try_from(index)
            .ok()
            .and_then(|index| self.audio_entries.lock().get(index).cloned());
        let (Some(source), Some(entry)) = (audio_source(menu), entry) else {
            return;
        };
        source.choose(&mut self.draft.lock(), entry.id);
        self.with_ui(|ui| show_audio_device(&ui, source, entry.device.as_deref()));
        self.show_pending_changes();
    }

    fn choose_folder(&self) {
        let current = self.draft.lock().save_directory.clone();
        let mut dialog = rfd::FileDialog::new();
        if current.exists() {
            dialog = dialog.set_directory(current);
        }
        let Some(folder) = dialog.pick_folder() else {
            return;
        };
        self.with_ui(|ui| ui.set_save_directory(folder.display().to_string().into()));
        self.draft.lock().save_directory = folder;
        self.check_folder();
        self.show_pending_changes();
    }

    /// Opens the folder that receives clips now, not one still to be applied.
    fn open_folder(&self) {
        let folder = self.applied.lock().save_directory.clone();
        let opened = std::fs::create_dir_all(&folder)
            .and_then(|()| Command::new("explorer").arg(&folder).spawn());
        if let Err(error) = opened {
            tracing::warn!(%error, folder = %folder.display(), "Could not open the clips folder");
        }
    }

    fn apply(&self, apply_to_runtime: &dyn Fn(&AppConfig, &AppConfig) -> Result<(), String>) {
        let next = self.draft.lock().clone();
        let previous = self.applied.lock().clone();
        if next == previous {
            self.show_pending_changes();
            return;
        }
        if let Err(error) = next.validate() {
            tracing::error!("The settings are not valid: {error}");
            self.show_status("INVALID SETTINGS");
            return;
        }

        self.show_status("APPLYING SETTINGS...");
        if let Err(error) = self.store.save(&next) {
            tracing::error!("Could not save settings.json: {error}");
            self.show_status("SAVE FAILED — RETRY");
            return;
        }
        if capture_options_changed(&previous, &next) {
            self.with_ui(|ui| ui.set_capture_status("RESTARTING CAPTURE ENGINE".into()));
        }
        if let Err(error) = apply_to_runtime(&next, &previous) {
            tracing::error!("Could not apply the settings: {error}");
            if let Err(error) = self.store.save(&previous) {
                tracing::error!("Could not restore settings.json: {error}");
            }
            self.show_status("APPLY FAILED — RETRY");
            return;
        }
        let status = if next.hotkey == previous.hotkey {
            "SETTINGS SAVED"
        } else {
            "HOTKEY READY"
        };
        *self.applied.lock() = next;
        self.show_pending_changes();
        publish_status(&self.ui, status, true);
    }
}

/// Its position in the drawing of the window.
fn place_index(place: NotificationPlace) -> i32 {
    let index = NotificationPlace::ALL
        .iter()
        .position(|each| *each == place);
    index.map_or(0, |index| index as i32)
}

/// Writes the name of a device next to its volume.
fn show_audio_device(ui: &AppWindow, source: AudioSource, name: Option<&str>) {
    let name = name.unwrap_or("No device").into();
    match source {
        AudioSource::SystemOutput => ui.set_system_device(name),
        AudioSource::Microphone => ui.set_microphone_device(name),
    }
}

fn audio_source(menu: AudioMenu) -> Option<AudioSource> {
    match menu {
        AudioMenu::Closed => None,
        AudioMenu::PcAudio => Some(AudioSource::SystemOutput),
        AudioMenu::Microphone => Some(AudioSource::Microphone),
    }
}

/// A chosen device that is not connected stays in the list, so that the window
/// does not hide what is saved.
fn audio_entries(list: DeviceList, chosen: Option<&str>) -> Vec<AudioEntry> {
    let default_device = list
        .devices
        .iter()
        .find(|device| Some(&device.id) == list.default_id.as_ref())
        .map(|device| device.name.clone());
    let missing = chosen.filter(|id| list.devices.iter().all(|device| device.id != *id));

    let connected = list.devices.into_iter().map(|device| AudioEntry {
        label: device.name.clone(),
        id: Some(device.id),
        device: Some(device.name),
    });
    let mut entries: Vec<AudioEntry> = connected.collect();
    entries.extend(missing.map(|id| AudioEntry {
        label: "Chosen device (not connected)".to_owned(),
        id: Some(id.to_owned()),
        // Until it is back, the default one records.
        device: default_device,
    }));
    if entries.is_empty() {
        entries.push(AudioEntry {
            label: "No device".to_owned(),
            id: None,
            device: None,
        });
    }
    entries
}

/// The slider moves in steps of five seconds.
fn snap_clip_seconds(seconds: i32) -> u16 {
    let steps = (seconds.clamp(30, 120) - 30 + 2) / 5;
    (30 + steps * 5) as u16
}

fn volume_percent(value: f32) -> u8 {
    value.round().clamp(0.0, 100.0) as u8
}

fn find<T: Copy>(options: &[(&str, T)], label: &str) -> Option<T> {
    let (_, value) = options.iter().find(|(name, _)| *name == label)?;
    Some(*value)
}

fn index_of<T: PartialEq>(options: &[(&str, T)], value: T) -> i32 {
    options
        .iter()
        .position(|(_, option)| *option == value)
        .map_or(0, |index| index as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_length_moves_in_steps_of_five_seconds() {
        for (value, expected) in [
            (0, 30),
            (30, 30),
            (32, 30),
            (33, 35),
            (118, 120),
            (500, 120),
        ] {
            assert_eq!(snap_clip_seconds(value), expected);
        }
    }

    #[test]
    fn the_audio_list_keeps_a_chosen_device_that_is_not_connected() {
        let device = |id: &str| AudioDevice {
            id: id.to_owned(),
            name: format!("{id} name"),
        };
        let list = || DeviceList {
            devices: vec![device("controller"), device("headset")],
            default_id: Some("controller".to_owned()),
        };
        let shown = |chosen| {
            audio_entries(list(), chosen)
                .into_iter()
                .map(|entry| (entry.id, entry.device.unwrap()))
                .collect::<Vec<_>>()
        };
        let entry = |id: Option<&str>, name: &str| (id.map(str::to_owned), name.to_owned());

        let connected = [
            entry(Some("controller"), "controller name"),
            entry(Some("headset"), "headset name"),
        ];
        assert_eq!(shown(None), connected);
        assert_eq!(shown(Some("headset")), connected);
        let missing = shown(Some("speakers"));
        assert_eq!(missing[..2], connected);
        assert_eq!(missing[2], entry(Some("speakers"), "controller name"));

        // A PC without devices says so.
        let entries = audio_entries(DeviceList::default(), None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label, "No device");
        assert_eq!(entries[0].id, None);
    }

    #[test]
    fn options_match_their_labels() {
        assert_eq!(find(&RESOLUTIONS, "720P"), Some(Resolution::P720));
        assert_eq!(find(&RESOLUTIONS, "4K"), None);
        assert_eq!(index_of(&RESOLUTIONS, Resolution::P1080), 2);
        assert_eq!(find(&FRAME_RATES, "60 FPS"), Some(FrameRate::Fps60));
        assert_eq!(index_of(&FRAME_RATES, FrameRate::Fps30), 0);
    }
}
