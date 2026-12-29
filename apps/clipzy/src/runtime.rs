//! The running parts that the settings can change: capture and the hotkey.

use std::sync::{
    Arc,
    mpsc::{Sender, SyncSender},
};

use clipzy_core::AppConfig;
use parking_lot::Mutex;
use slint::ComponentHandle;

use crate::{
    AppWindow,
    audio_devices::ChosenDevices,
    capture::{
        CaptureEngineEvent, CaptureOptions, CapturePowerEvent, WindowsCaptureEngine,
        capture_options_changed,
    },
    global_hotkey::GlobalHotkeyListener,
    replay_save::{self, ReplaySaveState, SaveJob, SharedReplaySaveState},
    settings::Settings,
};

/// Reaches whichever capture engine is running now.
#[derive(Clone, Default)]
pub struct PowerEvents(Arc<Mutex<Option<Sender<CapturePowerEvent>>>>);

impl PowerEvents {
    pub fn send(&self, event: CapturePowerEvent) {
        let delivered = self
            .0
            .lock()
            .as_ref()
            .is_some_and(|sender| sender.send(event).is_ok());
        if !delivered {
            tracing::warn!(?event, "Capture is not running; the event was ignored");
        }
    }
}

pub struct Runtime {
    ui: slint::Weak<AppWindow>,
    settings: Settings,
    engine: Option<WindowsCaptureEngine>,
    hotkey: Option<GlobalHotkeyListener>,
    save_state: SharedReplaySaveState,
    save_sender: SyncSender<SaveJob>,
    power_events: PowerEvents,
    audio_devices: ChosenDevices,
}

impl Runtime {
    /// Starts whatever can be started. The window says what is missing.
    pub fn start(
        ui: &AppWindow,
        config: &AppConfig,
        settings: Settings,
        save_sender: SyncSender<SaveJob>,
    ) -> Self {
        let mut runtime = Self {
            ui: ui.as_weak(),
            settings,
            engine: None,
            hotkey: None,
            save_state: Arc::new(Mutex::new(ReplaySaveState::new(config))),
            save_sender,
            power_events: PowerEvents::default(),
            audio_devices: ChosenDevices::default(),
        };
        runtime.audio_devices.set(config);
        match runtime.start_engine(config) {
            Ok(engine) => runtime.engine = Some(engine),
            Err(error) => {
                tracing::error!("Screen capture could not start: {error}");
                ui.set_capture_status("SCREEN CAPTURE UNAVAILABLE".into());
            }
        }
        runtime.connect_engine(config);
        match runtime.start_hotkey(&config.hotkey) {
            Ok(listener) => runtime.hotkey = Some(listener),
            Err(error) => {
                tracing::error!("The replay hotkey is unavailable: {error}");
                ui.set_settings_status("HOTKEY UNAVAILABLE".into());
            }
        }
        runtime
    }

    pub fn power_events(&self) -> PowerEvents {
        self.power_events.clone()
    }

    pub fn stop_hotkey(&mut self) {
        self.hotkey = None;
    }

    /// Switches from `previous` to `next`, or keeps `previous` running if that
    /// fails. Capture restarts only if one of its own settings changed, so the
    /// recorded replay survives any other change.
    pub fn apply(&mut self, next: &AppConfig, previous: &AppConfig) -> Result<(), String> {
        let restart_capture = capture_options_changed(previous, next);
        tracing::info!(restart_capture, hotkey = %next.hotkey, "Applying settings");
        if restart_capture {
            self.save_state.lock().ready = false;
        }
        self.audio_devices.set(next);

        let result = self.apply_hotkey(next, previous).and_then(|new_listener| {
            if restart_capture && let Err(error) = self.restart_engine(next, previous) {
                if next.hotkey != previous.hotkey
                    && let Some(listener) = &self.hotkey
                    && let Err(error) = listener.set_hotkey(&previous.hotkey)
                {
                    tracing::error!(%error, "Could not restore the previous hotkey");
                }
                return Err(error);
            }
            if new_listener.is_some() {
                self.hotkey = new_listener;
            }
            Ok(())
        });
        let current = if result.is_ok() { next } else { previous };
        self.audio_devices.set(current);
        self.connect_engine(current);
        result
    }

    /// Returns a listener if there was none to change.
    fn apply_hotkey(
        &self,
        next: &AppConfig,
        previous: &AppConfig,
    ) -> Result<Option<GlobalHotkeyListener>, String> {
        match &self.hotkey {
            _ if next.hotkey == previous.hotkey => Ok(None),
            Some(listener) => listener.set_hotkey(&next.hotkey).map(|()| None),
            None => self.start_hotkey(&next.hotkey).map(Some),
        }
    }

    fn start_hotkey(&self, label: &str) -> Result<GlobalHotkeyListener, String> {
        let state = Arc::clone(&self.save_state);
        let sender = self.save_sender.clone();
        let weak = self.ui.clone();
        let listener = GlobalHotkeyListener::start(label, move |timestamp_100ns, pressed_at| {
            replay_save::request_save(&state, &sender, &weak, timestamp_100ns, pressed_at);
        })?;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_settings_status("HOTKEY READY".into());
        }
        Ok(listener)
    }

    fn start_engine(&self, config: &AppConfig) -> Result<WindowsCaptureEngine, String> {
        let show_status = |status: &str| {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_capture_status(status.into());
            }
        };
        show_status("SCREEN CAPTURE STARTING");
        let weak = self.ui.clone();
        let settings = self.settings.clone();
        let engine = WindowsCaptureEngine::start(
            move |event| {
                let settings = settings.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| match event {
                    CaptureEngineEvent::FirstFrame => {
                        ui.set_capture_status("SCREEN CAPTURE ACTIVE".into());
                    }
                    CaptureEngineEvent::Recovering => {
                        ui.set_capture_status("CAPTURE RECOVERING".into());
                    }
                    CaptureEngineEvent::AudioDevice(source, device) => {
                        settings.audio_device_opened(source, device);
                    }
                });
            },
            CaptureOptions::from_config(config),
            &self.audio_devices,
        )?;
        show_status("WAITING FOR FIRST FRAME");
        Ok(engine)
    }

    fn restart_engine(&mut self, next: &AppConfig, previous: &AppConfig) -> Result<(), String> {
        // Two sessions cannot capture the same monitor: stop the old one first.
        self.engine = None;
        let error = match self.start_engine(next) {
            Ok(engine) => {
                self.engine = Some(engine);
                return Ok(());
            }
            Err(error) => error,
        };
        tracing::error!(%error, "Capture could not start with the new settings");
        match self.start_engine(previous) {
            Ok(engine) => {
                self.engine = Some(engine);
                Err(format!("The previous settings were restored: {error}"))
            }
            Err(restore_error) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_capture_status("SCREEN CAPTURE UNAVAILABLE".into());
                }
                Err(format!(
                    "{error}. The previous settings failed too: {restore_error}"
                ))
            }
        }
    }

    /// Points the hotkey and the power events at the current engine.
    fn connect_engine(&self, config: &AppConfig) {
        let engine = self.engine.as_ref();
        self.save_state.lock().update(
            config,
            engine.map(WindowsCaptureEngine::shared_buffer),
            engine.map(WindowsCaptureEngine::shared_audio_buffers),
        );
        *self.power_events.0.lock() = engine.map(WindowsCaptureEngine::power_event_sender);
    }
}
