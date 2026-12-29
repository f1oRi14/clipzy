//! Finds the audio devices of the PC and the ones the user chose.

use std::sync::Arc;

use clipzy_core::AppConfig;
use parking_lot::Mutex;
use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::Audio::{
            DEVICE_STATE_ACTIVE, EDataFlow, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
            eCapture, eConsole, eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize, STGM_READ,
        },
    },
    core::HSTRING,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    SystemOutput,
    Microphone,
}

impl AudioSource {
    fn flow(self) -> EDataFlow {
        match self {
            Self::SystemOutput => eRender,
            Self::Microphone => eCapture,
        }
    }

    /// The id saved in `config`. `None` until this source records for the first time.
    pub fn chosen(self, config: &AppConfig) -> &Option<String> {
        match self {
            Self::SystemOutput => &config.system_audio_device_id,
            Self::Microphone => &config.microphone_device_id,
        }
    }

    pub fn choose(self, config: &mut AppConfig, id: Option<String>) {
        match self {
            Self::SystemOutput => config.system_audio_device_id = id,
            Self::Microphone => config.microphone_device_id = id,
        }
    }
}

/// The chosen devices, shared with the threads that record them. A change
/// reaches them without restarting capture.
#[derive(Clone, Default)]
pub struct ChosenDevices(Arc<Mutex<AppConfig>>);

impl ChosenDevices {
    pub fn set(&self, config: &AppConfig) {
        *self.0.lock() = config.clone();
    }

    pub fn get(&self, source: AudioSource) -> Option<String> {
        source.chosen(&self.0.lock()).clone()
    }

    /// Keeps the first device that a source records, so that a new one, such as
    /// a controller, does not replace it when Windows makes it the default.
    pub fn keep(&self, source: AudioSource, id: &str) {
        let mut config = self.0.lock();
        if source.chosen(&config).is_none() {
            source.choose(&mut config, Some(id.to_owned()));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Default)]
pub struct DeviceList {
    pub devices: Vec<AudioDevice>,
    pub default_id: Option<String>,
}

/// Keeps COM ready on the current thread.
pub struct ComApartment;

impl ComApartment {
    pub fn initialize() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("Could not initialize COM for audio: {error}"))?;
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub struct DeviceFinder(IMMDeviceEnumerator);

impl DeviceFinder {
    /// The current thread needs a [`ComApartment`].
    pub fn new() -> Result<Self, String> {
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map(Self)
            .map_err(|error| format!("Could not ask Windows for audio devices: {error}"))
    }

    /// The chosen device while it is connected, otherwise the default one.
    pub fn find(&self, source: AudioSource, chosen: Option<&str>) -> Result<IMMDevice, String> {
        if let Some(device) = chosen.and_then(|id| self.connected(id)) {
            return Ok(device);
        }
        unsafe { self.0.GetDefaultAudioEndpoint(source.flow(), eConsole) }
            .map_err(|error| format!("Windows has no default device for {source:?}: {error}"))
    }

    fn connected(&self, id: &str) -> Option<IMMDevice> {
        let device = unsafe { self.0.GetDevice(&HSTRING::from(id)) }.ok()?;
        (unsafe { device.GetState() }.ok()? == DEVICE_STATE_ACTIVE).then_some(device)
    }

    fn list(&self, source: AudioSource) -> windows::core::Result<DeviceList> {
        let mut devices = Vec::new();
        unsafe {
            let found = self
                .0
                .EnumAudioEndpoints(source.flow(), DEVICE_STATE_ACTIVE)?;
            for index in 0..found.GetCount()? {
                // A device can disappear while the list is read.
                if let Ok(device) = found.Item(index)
                    && let Some(id) = device_id(&device)
                {
                    let name = device_name(&device);
                    devices.push(AudioDevice { id, name });
                }
            }
        }
        devices.sort_by_key(|device| device.name.to_lowercase());
        let default_id = self.find(source, None).ok().as_ref().and_then(device_id);
        Ok(DeviceList {
            devices,
            default_id,
        })
    }
}

/// Lists the connected devices. It can take a moment: do not call it from the
/// thread of the window.
pub fn list(source: AudioSource) -> Result<DeviceList, String> {
    let _com = ComApartment::initialize()?;
    DeviceFinder::new()?
        .list(source)
        .map_err(|error| format!("Could not list the audio devices: {error}"))
}

pub fn device_id(device: &IMMDevice) -> Option<String> {
    let id = unsafe { device.GetId() }.ok()?;
    let value = unsafe { id.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(id.0.cast())) };
    value
}

/// The name that Windows shows, such as "Headphones (HyperX Cloud II)".
pub fn device_name(device: &IMMDevice) -> String {
    let name = unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .and_then(|properties| properties.GetValue(&PKEY_Device_FriendlyName))
    }
    .map(|value| value.to_string())
    .unwrap_or_default();
    if name.is_empty() {
        "Unknown device".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_source_keeps_its_own_choice() {
        let mut config = AppConfig::default();
        let chosen = ChosenDevices::default();
        AudioSource::Microphone.choose(&mut config, Some("headset".to_owned()));
        chosen.set(&config);
        assert_eq!(chosen.get(AudioSource::SystemOutput), None);
        assert_eq!(
            chosen.get(AudioSource::Microphone).as_deref(),
            Some("headset")
        );
    }

    #[test]
    fn only_the_first_device_is_kept() {
        let chosen = ChosenDevices::default();
        chosen.keep(AudioSource::Microphone, "headset");
        chosen.keep(AudioSource::Microphone, "controller");
        assert_eq!(
            chosen.get(AudioSource::Microphone).as_deref(),
            Some("headset")
        );
        assert_eq!(chosen.get(AudioSource::SystemOutput), None);
    }

    /// `cargo test -p clipzy every_listed_device -- --ignored --nocapture`
    #[test]
    #[ignore = "needs an audio device"]
    fn every_listed_device_can_be_found_and_a_missing_one_uses_the_default() {
        let _com = ComApartment::initialize().unwrap();
        let finder = DeviceFinder::new().unwrap();
        for source in [AudioSource::SystemOutput, AudioSource::Microphone] {
            let list = list(source).unwrap();
            for device in &list.devices {
                let found = finder.find(source, Some(&device.id)).unwrap();
                assert_eq!(device_id(&found).as_ref(), Some(&device.id));
                assert_eq!(device_name(&found), device.name);
                println!(
                    "{source:?}: {}{}",
                    device.name,
                    if list.default_id.as_ref() == Some(&device.id) {
                        " (default)"
                    } else {
                        ""
                    }
                );
            }
            if list.default_id.is_some() {
                let found = finder.find(source, Some("not a device")).unwrap();
                assert_eq!(device_id(&found), list.default_id);
            }
        }
    }
}
