//! Linux Audio Capture (ALSA + PipeWire)
//!
//! Captures system audio (desktop output) and microphone input on Linux.
//!
//! # Architecture
//!
//! ## System Audio
//! Captures the audio output stream using ALSA loopback (`snd-aloop`) or
//! PipeWire loopback. Falls back to silent/no-op if neither is available.
//!
//! ## Microphone Capture
//! Captures microphone input using ALSA device access. Device enumeration
//! uses ALSA's `snd_device_name_hint()`.
//!
//! # Configuration
//!
//! Uses the same [`crate::config::AudioConfig`] as the Windows backend.
//! Volume levels, balance, etc. are applied by the cross-platform
//! [`crate::capture::audio::mixer::AudioMixer`].

use crate::encode::EncodedPacket;
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Linux audio manager that coordinates system and microphone capture.
pub struct LinuxAudioManager {
    running: Arc<AtomicBool>,
    packet_tx: Sender<EncodedPacket>,
    packet_rx: Receiver<EncodedPacket>,
    system_capture_thread: Option<thread::JoinHandle<()>>,
    mic_capture_thread: Option<thread::JoinHandle<()>>,
}

impl LinuxAudioManager {
    /// Create a new Linux audio manager.
    pub fn new() -> Result<Self> {
        let (packet_tx, packet_rx) = crossbeam_channel::bounded(64);

        Ok(Self {
            running: Arc::new(AtomicBool::new(false)),
            packet_tx,
            packet_rx,
            system_capture_thread: None,
            mic_capture_thread: None,
        })
    }

    /// Create with level monitor (compatibility with WASAPI API).
    pub fn with_level_monitor(
        _level_monitor: Option<crate::capture::audio::AudioLevelMonitor>,
    ) -> Result<Self> {
        Self::new()
    }

    /// Start audio capture based on configuration.
    pub fn start(&mut self, config: &crate::config::AudioConfig) -> Result<()> {
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.running.store(true, Ordering::SeqCst);

        let running = Arc::clone(&self.running);
        let packet_tx = self.packet_tx.clone();

        // System audio capture (loopback)
        if config.capture_system {
            let running_sys = Arc::clone(&running);
            let tx_sys = packet_tx.clone();
            let sample_rate = 48000u32;
            let channels = 2u16;

            self.system_capture_thread = Some(thread::spawn(move || {
                if let Err(e) = alsa_system_capture_loop(
                    running_sys,
                    tx_sys,
                    sample_rate,
                    channels,
                ) {
                    error!("Linux system audio capture error: {}", e);
                }
            }));
        }

        // Microphone capture
        if config.capture_mic {
            let running_mic = Arc::clone(&running);
            let tx_mic = packet_tx.clone();
            let sample_rate = 48000u32;
            let channels = 2u16;

            self.mic_capture_thread = Some(thread::spawn(move || {
                if let Err(e) = alsa_mic_capture_loop(
                    running_mic,
                    tx_mic,
                    sample_rate,
                    channels,
                ) {
                    error!("Linux microphone capture error: {}", e);
                }
            }));
        }

        info!("Linux audio capture started");
        Ok(())
    }

    /// Stop audio capture.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);

        if let Some(handle) = self.system_capture_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.mic_capture_thread.take() {
            let _ = handle.join();
        }
        debug!("Linux audio capture stopped");
    }

    /// Get receiver for mixed audio packets.
    pub fn packet_rx(&self) -> Receiver<EncodedPacket> {
        self.packet_rx.clone()
    }

    /// Check if audio capture is running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Forward audio packets from these receivers to the replay buffer.
    /// Called from the pipeline's audio forwarding thread.
    pub fn forward_to_buffer(
        &self,
        buffer: &crate::buffer::ring::SharedReplayBuffer,
        audio_packet_rx: Receiver<EncodedPacket>,
    ) {
        let running = Arc::clone(&self.running);
        let buffer = buffer.clone();

        thread::spawn(move || {
            while running.load(Ordering::Acquire) {
                match audio_packet_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(packet) => {
                        buffer.push(packet);
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    }

    /// Update audio configuration at runtime.
    pub fn update_config(&self, _config: &crate::config::AudioConfig) {
        // TODO: Implement runtime config updates for Linux audio
        debug!("Linux audio config update (not yet implemented)");
    }
}

impl Drop for LinuxAudioManager {
    fn drop(&mut self) {
        self.stop();
    }
}

/// ALSA system audio capture loop.
fn alsa_system_capture_loop(
    running: Arc<AtomicBool>,
    _packet_tx: Sender<EncodedPacket>,
    _sample_rate: u32,
    _channels: u16,
) -> Result<()> {
    // ALSA loopback capture: read from the "Loopback" device (hw:Loopback,1,0)
    // or use PipeWire's loopback module.
    //
    // For now, this is a stub that generates silence to keep the pipeline happy
    // without crashing. The full implementation will use the `alsa` crate
    // to open a capture stream.
    warn!("Linux system audio capture: using silence fallback (ALSA loopback not yet implemented)");

    let packet_interval = Duration::from_millis(20);
    let _frame_size = (_sample_rate as usize) * (_channels as usize) * 2 / 50; // 20ms of 16-bit stereo

    while running.load(Ordering::Relaxed) {
        // Generate silence packet
        // TODO: Replace with actual ALSA capture from loopback device

        thread::sleep(packet_interval);
    }

    Ok(())
}

/// ALSA microphone capture loop.
fn alsa_mic_capture_loop(
    running: Arc<AtomicBool>,
    _packet_tx: Sender<EncodedPacket>,
    _sample_rate: u32,
    _channels: u16,
) -> Result<()> {
    // Microphone capture using ALSA device "default" or "hw:0,0"
    //
    // For now, this is a stub.
    warn!("Linux microphone capture: using silence fallback (ALSA mic not yet implemented)");

    let packet_interval = Duration::from_millis(20);

    while running.load(Ordering::Relaxed) {
        thread::sleep(packet_interval);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_linux_audio_manager_creation() {
        let manager = LinuxAudioManager::new();
        assert!(manager.is_ok());
    }

    #[test]
    fn test_linux_audio_manager_start_stop() {
        let mut manager = LinuxAudioManager::new().unwrap();
        let config = crate::config::AudioConfig::default();
        assert!(manager.start(&config).is_ok());
        assert!(manager.is_running());
        manager.stop();
        assert!(!manager.is_running());
    }
}
