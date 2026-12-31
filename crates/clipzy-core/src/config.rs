use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

const MIN_CLIP_SECONDS: u16 = 5;
const MAX_CLIP_SECONDS: u16 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum Resolution {
    P480,
    P720,
    #[default]
    P1080,
}

const RESOLUTION_VARIANTS: &[&str] = &["p480", "p720", "p1080"];

impl Resolution {
    pub const ALL: [Self; 3] = [Self::P480, Self::P720, Self::P1080];

    pub const fn label(self) -> &'static str {
        match self {
            Self::P480 => "480p",
            Self::P720 => "720p",
            Self::P1080 => "1080p",
        }
    }

    /// Height in pixels of the encoded frame. The width follows the monitor's
    /// aspect ratio.
    pub const fn height(self) -> u32 {
        match self {
            Self::P480 => 480,
            Self::P720 => 720,
            Self::P1080 => 1080,
        }
    }
}

impl<'de> Deserialize<'de> for Resolution {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "p480" => Ok(Self::P480),
            "p720" => Ok(Self::P720),
            "p1080" => Ok(Self::P1080),
            // 1440p and 4K were retired. Older settings.json files that still
            // contain them migrate to the highest supported option instead of
            // failing to load.
            "p1440" | "p2160" => Ok(Self::P1080),
            other => Err(<D::Error as serde::de::Error>::unknown_variant(
                other,
                RESOLUTION_VARIANTS,
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum FrameRate {
    Fps30,
    #[default]
    Fps60,
}

const FRAME_RATE_VARIANTS: &[&str] = &["fps30", "fps60"];

impl FrameRate {
    pub const ALL: [Self; 2] = [Self::Fps30, Self::Fps60];

    pub const fn value(self) -> u16 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
        }
    }
}

impl<'de> Deserialize<'de> for FrameRate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "fps30" => Ok(Self::Fps30),
            "fps60" => Ok(Self::Fps60),
            // 120 FPS was retired; migrate older settings to 60 FPS.
            "fps120" => Ok(Self::Fps60),
            other => Err(<D::Error as serde::de::Error>::unknown_variant(
                other,
                FRAME_RATE_VARIANTS,
            )),
        }
    }
}

/// Where the notification of a clip shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationPlace {
    TopLeft,
    Top,
    #[default]
    TopRight,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl NotificationPlace {
    /// In reading order.
    pub const ALL: [Self; 6] = [
        Self::TopLeft,
        Self::Top,
        Self::TopRight,
        Self::BottomLeft,
        Self::Bottom,
        Self::BottomRight,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Requested replay duration in seconds. Custom values are allowed from 5 to 600.
    pub clip_seconds: u16,
    pub resolution: Resolution,
    pub frame_rate: FrameRate,
    /// System output volume applied to saved replays (0-100 percent).
    pub system_audio_volume_percent: u8,
    /// Microphone volume applied to saved replays (0-100 percent).
    pub microphone_volume_percent: u8,
    /// Windows identifiers of the chosen devices. `None` until the first
    /// recording, which keeps the default ones.
    pub system_audio_device_id: Option<String>,
    pub microphone_device_id: Option<String>,
    pub save_directory: PathBuf,
    /// Canonical shortcut label, e.g. "F8" or "CTRL + ALT + F10".
    pub hotkey: String,
    pub start_with_windows: bool,
    /// When true, closing the window hides clipzy in the system tray instead of exiting.
    pub close_to_tray: bool,
    /// Reads the screen in a way that never draws a border. For PCs where Windows
    /// draws it even though clipzy may hide it.
    pub yellow_border_fix: bool,
    /// Windows identifier of the monitor to record. `None` follows the main one.
    pub monitor_id: Option<String>,
    /// Tells on the screen that a clip was saved.
    pub clip_notification: bool,
    pub notification_place: NotificationPlace,
    /// Volume of the sound of a saved clip (0-100 percent). Silent by default,
    /// because the next clip records it.
    pub clip_sound_percent: u8,
    /// Asks GitHub for new versions. Without it, clipzy never connects by itself.
    pub check_for_updates: bool,
    /// The last version that opened the window to offer itself. Each one does it once.
    pub offered_version: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let videos = dirs::video_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));

        Self {
            clip_seconds: 60,
            resolution: Resolution::P1080,
            frame_rate: FrameRate::Fps60,
            system_audio_volume_percent: 100,
            microphone_volume_percent: 100,
            system_audio_device_id: None,
            microphone_device_id: None,
            save_directory: videos.join("clipzy"),
            hotkey: "F8".to_owned(),
            start_with_windows: false,
            close_to_tray: true,
            yellow_border_fix: false,
            monitor_id: None,
            clip_notification: true,
            notification_place: NotificationPlace::TopRight,
            clip_sound_percent: 0,
            check_for_updates: true,
            offered_version: None,
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(MIN_CLIP_SECONDS..=MAX_CLIP_SECONDS).contains(&self.clip_seconds) {
            return Err(ConfigError::InvalidClipDuration(self.clip_seconds));
        }

        if !is_valid_hotkey(&self.hotkey) {
            return Err(ConfigError::InvalidHotkey);
        }

        if self.save_directory.as_os_str().is_empty() {
            return Err(ConfigError::EmptySaveDirectory);
        }

        if [&self.system_audio_device_id, &self.microphone_device_id]
            .iter()
            .any(|id| id.as_deref() == Some(""))
        {
            return Err(ConfigError::InvalidAudioDevice);
        }
        let volumes = [
            self.system_audio_volume_percent,
            self.microphone_volume_percent,
            self.clip_sound_percent,
        ];
        if volumes.iter().any(|percent| *percent > 100) {
            return Err(ConfigError::InvalidVolumePercent);
        }

        Ok(())
    }
}

fn is_valid_hotkey(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 || value.trim() != value {
        return false;
    }

    let parts: Vec<&str> = value.split(" + ").collect();
    if parts.is_empty() || parts.len() > 5 {
        return false;
    }

    let modifiers = ["CTRL", "ALT", "SHIFT", "WIN"];
    let mut seen = Vec::new();
    for modifier in &parts[..parts.len() - 1] {
        if !modifiers.contains(modifier) || seen.contains(modifier) {
            return false;
        }
        seen.push(*modifier);
    }

    let key = parts[parts.len() - 1];
    if modifiers.contains(&key) {
        return false;
    }

    let function_key = key
        .strip_prefix('F')
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (1..=24).contains(&number));
    let alphanumeric = key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric();
    let punctuation = key.len() == 1 && key.as_bytes()[0].is_ascii_punctuation();
    let named = matches!(
        key,
        "SPACE"
            | "ENTER"
            | "TAB"
            | "BACKSPACE"
            | "DELETE"
            | "INSERT"
            | "HOME"
            | "END"
            | "PAGE UP"
            | "PAGE DOWN"
            | "UP"
            | "DOWN"
            | "LEFT"
            | "RIGHT"
            | "CAPS LOCK"
            | "SCROLL LOCK"
            | "PAUSE"
            | "SYSREQ"
            | "STOP"
            | "MENU"
            | "BACK"
            | "BACKTAB"
    );

    function_key || alphanumeric || punctuation || named
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("clip duration must be between 5 and 600 seconds (got {0})")]
    InvalidClipDuration(u16),
    #[error("the global hotkey must contain supported modifiers and one main key")]
    InvalidHotkey,
    #[error("the save directory cannot be empty")]
    EmptySaveDirectory,
    #[error("the identifier of an audio device cannot be empty")]
    InvalidAudioDevice,
    #[error("audio volume must be between 0 and 100 percent")]
    InvalidVolumePercent,
    #[error("configuration directory is not available on this system")]
    ConfigDirectoryUnavailable,
    #[error("could not access configuration at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("configuration JSON is invalid at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Loads and stores the user's settings in the local application-data folder.
/// No clip history or media metadata is written here.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

/// Result of loading settings, including whether an unusable file was preserved
/// and replaced with safe defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLoad {
    pub config: AppConfig,
    pub recovery: Option<ConfigRecovery>,
}

/// Details about a settings file moved aside during automatic recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRecovery {
    pub original_path: PathBuf,
    pub preserved_path: PathBuf,
    pub reason: String,
}

impl ConfigStore {
    pub fn discover() -> Result<Self, ConfigError> {
        let root = dirs::config_local_dir().ok_or(ConfigError::ConfigDirectoryUnavailable)?;
        Ok(Self::at(root.join("clipzy").join("settings.json")))
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<AppConfig, ConfigError> {
        self.load_with_recovery().map(|loaded| loaded.config)
    }

    /// Loads settings and safely recovers from malformed or semantically invalid
    /// configuration files. The original file is renamed beside itself rather
    /// than deleted, so the user's data remains available for diagnosis.
    /// Filesystem read/rename errors are still returned; they are never silently
    /// treated as corrupt settings.
    pub fn load_with_recovery(&self) -> Result<ConfigLoad, ConfigError> {
        let settings_exist = self.path.try_exists().map_err(|source| ConfigError::Io {
            path: self.path.clone(),
            source,
        })?;
        if !settings_exist {
            return Ok(ConfigLoad {
                config: AppConfig::default(),
                recovery: None,
            });
        }

        let contents = fs::read_to_string(&self.path).map_err(|source| ConfigError::Io {
            path: self.path.clone(),
            source,
        })?;

        let config: AppConfig = match serde_json::from_str(&contents) {
            Ok(config) => config,
            Err(error) => {
                return self.recover_from_unusable_file(format!("invalid JSON: {error}"));
            }
        };

        if let Err(error) = config.validate() {
            return self.recover_from_unusable_file(format!("settings validation failed: {error}"));
        }

        Ok(ConfigLoad {
            config,
            recovery: None,
        })
    }

    fn recover_from_unusable_file(&self, reason: String) -> Result<ConfigLoad, ConfigError> {
        let preserved_path = self.unique_recovery_path()?;
        fs::rename(&self.path, &preserved_path).map_err(|source| ConfigError::Io {
            path: self.path.clone(),
            source,
        })?;

        Ok(ConfigLoad {
            config: AppConfig::default(),
            recovery: Some(ConfigRecovery {
                original_path: self.path.clone(),
                preserved_path,
                reason,
            }),
        })
    }

    fn unique_recovery_path(&self) -> Result<PathBuf, ConfigError> {
        let parent = self
            .path
            .parent()
            .ok_or(ConfigError::ConfigDirectoryUnavailable)?;
        let file_name = self
            .path
            .file_name()
            .ok_or(ConfigError::ConfigDirectoryUnavailable)?
            .to_string_lossy();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| ConfigError::Io {
                path: self.path.clone(),
                source: io::Error::other(error),
            })?
            .as_nanos();

        let mut candidate = parent.join(format!("{file_name}.corrupt-{timestamp}"));
        let mut suffix = 0_u32;
        while candidate.exists() {
            suffix = suffix.saturating_add(1);
            candidate = parent.join(format!("{file_name}.corrupt-{timestamp}-{suffix}"));
        }
        Ok(candidate)
    }

    /// Writes a complete replacement file and renames it into place so a crash
    /// cannot leave a half-written JSON document.
    pub fn save(&self, config: &AppConfig) -> Result<(), ConfigError> {
        config.validate()?;
        let parent = self
            .path
            .parent()
            .ok_or(ConfigError::ConfigDirectoryUnavailable)?;
        fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

        let bytes =
            serde_json::to_vec_pretty(config).expect("AppConfig serialization is infallible");
        let mut temp_file =
            tempfile::NamedTempFile::new_in(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        temp_file
            .write_all(&bytes)
            .map_err(|source| ConfigError::Io {
                path: self.path.clone(),
                source,
            })?;
        temp_file
            .as_file()
            .sync_all()
            .map_err(|source| ConfigError::Io {
                path: self.path.clone(),
                source,
            })?;
        temp_file
            .persist(&self.path)
            .map_err(|error| ConfigError::Io {
                path: self.path.clone(),
                source: error.error,
            })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe_and_use_clipzy_folder() {
        let config = AppConfig::default();
        assert_eq!(config.clip_seconds, 60);
        assert_eq!(config.hotkey, "F8");
        assert_eq!(config.system_audio_volume_percent, 100);
        assert_eq!(config.microphone_volume_percent, 100);
        assert!(config.save_directory.ends_with("clipzy"));
    }

    #[test]
    fn settings_that_no_longer_exist_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(
            &path,
            r#"{"capture_mode":"window","window_id":"game-window","clip_seconds":60,"resolution":"p1080","frame_rate":"fps60","quality":"balanced","system_audio_enabled":true,"microphone_enabled":false,"microphone_device_id":null,"save_directory":"Videos/clipzy","hotkey":"F8","start_with_windows":false}"#,
        )
        .unwrap();
        let config = ConfigStore::at(path).load().unwrap();
        let serialized = serde_json::to_value(&config).unwrap();
        for retired in ["capture_mode", "window_id", "quality", "microphone_enabled"] {
            assert!(serialized.get(retired).is_none());
        }
        assert_eq!(config.system_audio_volume_percent, 100);
        assert_eq!(config.microphone_volume_percent, 100);
    }

    #[test]
    fn retired_resolutions_become_supported_ones() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(
            &path,
            r#"{"clip_seconds":60,"resolution":"p2160","frame_rate":"fps120","save_directory":"Videos/clipzy","hotkey":"F8"}"#,
        )
        .unwrap();
        let config = ConfigStore::at(&path).load().unwrap();
        assert_eq!(config.resolution, Resolution::P1080);
        assert_eq!(config.frame_rate, FrameRate::Fps60);

        fs::write(
            &path,
            r#"{"clip_seconds":60,"resolution":"p1440","save_directory":"Videos/clipzy","hotkey":"F8"}"#,
        )
        .unwrap();
        let config = ConfigStore::at(&path).load().unwrap();
        assert_eq!(config.resolution, Resolution::P1080);
    }

    #[test]
    fn unknown_resolutions_are_rejected() {
        for resolution in Resolution::ALL {
            let json = serde_json::to_string(&resolution).unwrap();
            let parsed: Resolution = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, resolution);
        }
        assert_eq!(
            serde_json::to_string(&Resolution::P480).unwrap(),
            "\"p480\""
        );
        assert!(serde_json::from_str::<Resolution>("\"p999\"").is_err());
        assert!(serde_json::from_str::<FrameRate>("\"fps240\"").is_err());
    }

    #[test]
    fn close_to_tray_defaults_on_and_older_settings_files_still_load() {
        assert!(AppConfig::default().close_to_tray);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(
            &path,
            r#"{"clip_seconds":60,"resolution":"p1080","frame_rate":"fps60","save_directory":"Videos/clipzy","hotkey":"F8","start_with_windows":true}"#,
        )
        .unwrap();
        let config = ConfigStore::at(&path).load().unwrap();
        assert!(config.start_with_windows);
        assert!(config.close_to_tray);
        assert!(!config.yellow_border_fix);
        assert!(config.clip_notification);
        assert!(config.check_for_updates);
        assert_eq!(config.clip_sound_percent, 0);
        assert_eq!(config.system_audio_device_id, None);
    }

    #[test]
    fn malformed_json_is_preserved_and_defaults_are_returned() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let malformed = r#"{"clip_seconds": 45, "hotkey": "F8""#;
        fs::write(&path, malformed).unwrap();

        let loaded = ConfigStore::at(&path).load_with_recovery().unwrap();
        let recovery = loaded.recovery.expect("corrupt file should be preserved");

        assert_eq!(loaded.config, AppConfig::default());
        assert_eq!(recovery.original_path, path);
        assert!(recovery.preserved_path.exists());
        assert_eq!(
            fs::read_to_string(recovery.preserved_path).unwrap(),
            malformed
        );
        assert!(!path.exists());
        assert!(recovery.reason.contains("invalid JSON"));
    }

    #[test]
    fn invalid_settings_are_kept_aside() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let invalid = r#"{"clip_seconds": 999, "save_directory": "Videos/clipzy", "hotkey": "F8"}"#;
        fs::write(&path, invalid).unwrap();

        let loaded = ConfigStore::at(&path).load_with_recovery().unwrap();
        let recovery = loaded
            .recovery
            .expect("invalid settings should be preserved");

        assert_eq!(loaded.config, AppConfig::default());
        assert_eq!(
            fs::read_to_string(recovery.preserved_path).unwrap(),
            invalid
        );
        assert!(!path.exists());
        assert!(recovery.reason.contains("settings validation failed"));
    }

    #[test]
    fn missing_settings_use_the_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");

        let loaded = ConfigStore::at(&path).load_with_recovery().unwrap();

        assert_eq!(loaded.config, AppConfig::default());
        assert_eq!(loaded.recovery, None);
        assert!(!path.exists());
    }

    #[test]
    fn valid_settings_load_without_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let config = AppConfig::default();
        fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

        let loaded = ConfigStore::at(&path).load_with_recovery().unwrap();

        assert_eq!(loaded.config, config);
        assert_eq!(loaded.recovery, None);
    }

    #[test]
    fn invalid_custom_duration_is_rejected() {
        let mut config = AppConfig::default();
        config.clip_seconds = 601;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidClipDuration(601))
        ));
    }

    #[test]
    fn volume_percentages_must_stay_within_zero_and_one_hundred() {
        let mut config = AppConfig::default();
        config.system_audio_volume_percent = 101;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidVolumePercent)
        ));

        config.system_audio_volume_percent = 100;
        config.microphone_volume_percent = 101;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidVolumePercent)
        ));
    }

    #[test]
    fn hotkey_validation_accepts_a_single_key_and_modifier_chords() {
        let mut config = AppConfig::default();
        assert!(config.validate().is_ok());

        config.hotkey = "CTRL + F8".to_owned();
        assert!(config.validate().is_ok());

        config.hotkey = "CTRL + ALT + SHIFT + F10".to_owned();
        assert!(config.validate().is_ok());

        config.hotkey = "WIN + Q".to_owned();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn invalid_hotkeys_are_rejected() {
        let mut config = AppConfig::default();
        config.hotkey = "CTRL + ALT".to_owned();
        assert!(matches!(config.validate(), Err(ConfigError::InvalidHotkey)));

        config.hotkey = "CTRL + CTRL + F8".to_owned();
        assert!(matches!(config.validate(), Err(ConfigError::InvalidHotkey)));

        config.hotkey = "CTRL + F25".to_owned();
        assert!(matches!(config.validate(), Err(ConfigError::InvalidHotkey)));
    }

    #[test]
    fn settings_round_trip_without_clip_history() {
        let temp = tempfile::tempdir().unwrap();
        let store = ConfigStore::at(temp.path().join("settings.json"));
        let mut config = AppConfig::default();
        config.clip_seconds = 45;
        config.system_audio_device_id = Some("speakers".to_owned());
        config.microphone_device_id = Some("device-id".to_owned());
        config.monitor_id = Some("monitor".to_owned());
        config.notification_place = NotificationPlace::BottomLeft;

        store.save(&config).unwrap();
        config.clip_seconds = 90;
        store.save(&config).unwrap();
        let loaded = store.load().unwrap();

        assert_eq!(loaded, config);
        let json = fs::read_to_string(store.path()).unwrap();
        assert!(!json.contains("clips"));
        assert!(!json.contains("history"));
    }
}
