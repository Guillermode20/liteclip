//! Audio Capture
//!
//! Provides system audio and microphone capture for recording.
//!
//! ## Windows
//! Uses WASAPI loopback for system audio and WASAPI capture for microphone.
//!
//! ## Linux
//! Uses ALSA or PipeWire for system audio and microphone capture.

pub mod level_monitor;
pub mod mixer;

// Audio device info (platform-specific)
#[cfg(windows)]
pub mod device_info;
#[cfg(not(windows))]
#[path = "device_info_stub.rs"]
pub mod device_info;

pub use level_monitor::AudioLevelMonitor;
pub use mixer::AudioMixer;

// Platform-specific audio capture
#[cfg(windows)]
pub mod wasapi;
#[cfg(windows)]
pub use wasapi::WasapiAudioManager;
#[cfg(windows)]
pub use wasapi::WasapiMicCapture;
#[cfg(windows)]
pub use wasapi::WasapiSystemCapture;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub use linux::LinuxAudioManager;

/// Platform-agnostic audio manager type alias.
/// Resolves to the platform-specific audio manager.
#[cfg(windows)]
pub type PlatformAudioManager = WasapiAudioManager;
#[cfg(target_os = "linux")]
pub type PlatformAudioManager = LinuxAudioManager;
