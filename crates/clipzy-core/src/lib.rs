//! The parts of clipzy that do not need Windows: settings and replay buffers.

pub mod audio_buffer;
pub mod audio_normalize;
pub mod buffer;
pub mod config;
pub mod save_cooldown;

pub use audio_buffer::{AudioBuffer, AudioBufferError, AudioChunk, AudioSnapshot};
pub use audio_normalize::{
    AudioNormalizeError, NormalizedAudio, PcmFormat, StreamingAudioNormalizer, normalize_packet,
};
pub use buffer::{
    BufferError, BufferLimits, BufferSnapshot, CircularBuffer, SegmentRef,
    remove_abandoned_sessions,
};
pub use config::{
    AppConfig, CaptureMode, ConfigError, ConfigLoad, ConfigRecovery, ConfigStore, FrameRate,
    Resolution,
};
pub use save_cooldown::SaveCooldown;

/// The user's desktop, where clips go when the chosen folder cannot be used.
pub fn desktop_directory() -> Option<std::path::PathBuf> {
    dirs::desktop_dir()
}
