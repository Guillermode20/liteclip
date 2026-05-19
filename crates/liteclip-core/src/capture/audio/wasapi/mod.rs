//! WASAPI Audio Capture (Windows)
//!
//! This module implements audio capture using Windows Audio Session API (WASAPI).
//!
//! # Features
//!
//! - **System Audio Capture**: Loopback mode captures all system audio
//! - **Microphone Capture**: Direct capture from microphone device
//! - **Audio Mixing**: Combines system and mic audio with volume control
//! - **Noise Suppression**: Optional adaptive hiss gate to reduce low-level noise

pub mod manager;
pub mod mic;
pub mod system;

pub use manager::WasapiAudioManager;
pub use mic::WasapiMicCapture;
pub use system::WasapiSystemCapture;
