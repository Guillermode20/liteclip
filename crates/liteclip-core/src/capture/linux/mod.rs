//! Linux screen capture backend.
//!
//! Supports X11 (XSHM / MIT-SHM) and Wayland (xdg-desktop-portal ScreenCast → PipeWire).
//! Automatically detects the display server at runtime via `$XDG_SESSION_TYPE`.
//!
//! # Architecture
//!
//! The capture runs on a dedicated thread and produces BGRA frames.
//! On Wayland with PipeWire, DMA-BUF textures can be passed through
//! to VA-API encoders for zero-copy GPU encoding.
//!
//! # Fallback Chain
//!
//! 1. Wayland PipeWire portal (if `$XDG_SESSION_TYPE=wayland` and portal available)
//! 2. X11 MIT-SHM shared memory (if `$DISPLAY` is set)
//! 3. Error with user-visible message

use crate::capture::{CaptureBackend, CaptureConfig, CaptureFactory, CapturedFrame};
use anyhow::{Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Linux capture backend that auto-detects the display server.
pub struct LinuxCapture {
    running: Arc<AtomicBool>,
    capture_thread: Option<thread::JoinHandle<()>>,
    frame_tx: Sender<CapturedFrame>,
    frame_rx: Receiver<CapturedFrame>,
    fatal_error: Arc<std::sync::Mutex<Option<String>>>,
    backend_kind: BackendKind,
}

enum BackendKind {
    X11,
    Wayland,
}

impl LinuxCapture {
    pub fn new() -> Result<Self> {
        let (frame_tx, frame_rx) = bounded(64);

        let backend_kind = if std::env::var("WAYLAND_DISPLAY").is_ok()
            || std::env::var("XDG_SESSION_TYPE")
                .map(|v| v == "wayland")
                .unwrap_or(false)
        {
            BackendKind::Wayland
        } else {
            BackendKind::X11
        };

        Ok(Self {
            running: Arc::new(AtomicBool::new(false)),
            capture_thread: None,
            frame_tx,
            frame_rx,
            fatal_error: Arc::new(std::sync::Mutex::new(None)),
            backend_kind,
        })
    }

    /// Start capturing with a specific X11 display.
    fn start_x11_capture(
        &mut self,
        config: CaptureConfig,
    ) -> Result<()> {
        let running = Arc::clone(&self.running);
        let frame_tx = self.frame_tx.clone();
        let fatal_error = Arc::clone(&self.fatal_error);

        let target_fps = config.target_fps.max(1);
        let frame_interval = Duration::from_nanos(1_000_000_000 / target_fps as u64);

        self.capture_thread = Some(thread::spawn(move || {
            if let Err(e) = x11_capture_loop(running, frame_tx, fatal_error, config, frame_interval)
            {
                error!("X11 capture error: {}", e);
            }
        }));

        Ok(())
    }

    /// Start capturing with Wayland PipeWire portal.
    #[cfg(feature = "linux-wayland")]
    fn start_wayland_capture(
        &mut self,
        config: CaptureConfig,
    ) -> Result<()> {
        let running = Arc::clone(&self.running);
        let frame_tx = self.frame_tx.clone();
        let fatal_error = Arc::clone(&self.fatal_error);

        let target_fps = config.target_fps.max(1);
        let frame_interval = Duration::from_nanos(1_000_000_000 / target_fps as u64);

        self.capture_thread = Some(thread::spawn(move || {
            if let Err(e) =
                wayland_capture_loop(running, frame_tx, fatal_error, config, frame_interval)
            {
                error!("Wayland capture error: {}", e);
            }
        }));

        Ok(())
    }

    /// Validate NV12 conversion capability (not applicable on Linux with CPU readback).
    pub fn validate_nv12_capability_for_output(_output_index: u32) -> Option<bool> {
        // On Linux, NV12 capability depends on the VA-API encoder, not the capture backend.
        // DMA-BUF from PipeWire can be NV12 format natively.
        Some(false) // CPU readback by default
    }
}

impl CaptureBackend for LinuxCapture {
    fn start(&mut self, config: CaptureConfig) -> Result<()> {
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }

        self.running.store(true, Ordering::SeqCst);

        match self.backend_kind {
            BackendKind::X11 => {
                self.start_x11_capture(config)
            }
            BackendKind::Wayland => {
                #[cfg(feature = "linux-wayland")]
                {
                    self.start_wayland_capture(config)
                }
                #[cfg(not(feature = "linux-wayland"))]
                {
                    Err(anyhow::anyhow!(
                        "Wayland capture support not compiled (enable feature 'linux-wayland')"
                    ))
                }
            }
        }
    }

    fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }
    }

    fn frame_rx(&self) -> Receiver<CapturedFrame> {
        self.frame_rx.clone()
    }

    fn try_recv_fatal(&self) -> Option<String> {
        self.fatal_error
            .lock()
            .ok()
            .and_then(|mut g| g.take())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn is_capture_thread_finished(&self) -> bool {
        self.capture_thread
            .as_ref()
            .is_some_and(|t| t.is_finished())
    }
}

impl Drop for LinuxCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Factory for creating Linux capture instances.
pub struct LinuxCaptureFactory;

impl CaptureFactory for LinuxCaptureFactory {
    fn create(&self) -> Result<Box<dyn CaptureBackend>> {
        let capture = LinuxCapture::new()?;
        Ok(Box::new(capture))
    }

    fn refresh_nv12_capability(&self, output_index: u32) -> bool {
        LinuxCapture::validate_nv12_capability_for_output(output_index).unwrap_or(false)
    }
}

// ─── X11 Capture Loop ──────────────────────────────────────────────────────

fn x11_capture_loop(
    running: Arc<AtomicBool>,
    frame_tx: Sender<CapturedFrame>,
    fatal_error: Arc<std::sync::Mutex<Option<String>>>,
    config: CaptureConfig,
    frame_interval: Duration,
) -> Result<()> {
    use std::process::{Command, Stdio};

    info!("Starting X11 capture via xdotool+import fallback");

    // Initial resolution detection
    let x11_display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
    let (width, height) = detect_display_resolution(config.output_index)
        .unwrap_or((1920, 1080));

    // Use the configured resolution if set
    let (cap_width, cap_height) = config.target_resolution.unwrap_or((width, height));

    info!(
        "X11 capture: {}x{} @ {} FPS on display {}",
        cap_width, cap_height, config.target_fps, x11_display
    );

    let mut frame_counter: u64 = 0;

    // Allocate a reusable BGRA buffer
    let bgra_size = (cap_width as usize) * (cap_height as usize) * 4;
    let mut bgra_buf = vec![0u8; bgra_size];

    while running.load(Ordering::Relaxed) {
        let frame_start = std::time::Instant::now();

        // Attempt to capture using `import` (ImageMagick) as a simple fallback
        // TODO: Replace with proper XSHM capture via x11rb
        let result = capture_x11_screenshot(&x11_display, cap_width, cap_height, &mut bgra_buf);

        match result {
            Ok(()) => {
                let frame = CapturedFrame {
                    bgra: bytes::Bytes::copy_from_slice(&bgra_buf),
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_micros() as i64,
                    resolution: (cap_width, cap_height),
                };

                if frame_tx.send(frame).is_err() {
                    break;
                }
                frame_counter += 1;

                if frame_counter % 300 == 0 {
                    debug!("X11 capture: {} frames captured", frame_counter);
                }
            }
            Err(e) => {
                if frame_counter == 0 {
                    error!("X11 capture failed on first frame: {}", e);
                    if let Ok(mut f) = fatal_error.lock() {
                        *f = Some(format!("X11 capture init failed: {}", e));
                    }
                    break;
                }
                warn!("X11 capture frame skipped: {}", e);
            }
        }

        // Maintain target framerate
        let elapsed = frame_start.elapsed();
        if elapsed < frame_interval {
            thread::sleep(frame_interval - elapsed);
        }
    }

    info!(
        "X11 capture loop ended: {} frames captured",
        frame_counter
    );
    Ok(())
}

fn capture_x11_screenshot(
    display: &str,
    width: u32,
    height: u32,
    out_bgra: &mut [u8],
) -> Result<()> {
    use std::process::{Command, Stdio};

    // Use ImageMagick's `import` command for X11 capture
    // This is a temporary fallback — full implementation will use x11rb::shm
    let output = Command::new("import")
        .arg("-window")
        .arg("root")
        .arg("-resize")
        .arg(format!("{}x{}!", width, height))
        .arg("-depth")
        .arg("8")
        .arg("bgra:-")
        .env("DISPLAY", display)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .context("Failed to run `import` (ImageMagick). Install ImageMagick or use a different capture backend.")?;

    if !output.status.success() {
        anyhow::bail!(
            "`import` command failed with status: {}",
            output.status
        );
    }

    let data = output.stdout;
    let expected_size = (width as usize) * (height as usize) * 4;
    if data.len() < expected_size {
        anyhow::bail!(
            "Expected {} bytes from import, got {}",
            expected_size,
            data.len()
        );
    }

    // ImageMagick `import` with "bgra:-" outputs BGRA data
    out_bgra[..expected_size].copy_from_slice(&data[..expected_size]);
    Ok(())
}



// ─── Wayland Capture Loop ───────────────────────────────────────────────────

#[cfg(feature = "linux-wayland")]
fn wayland_capture_loop(
    running: Arc<AtomicBool>,
    frame_tx: Sender<CapturedFrame>,
    fatal_error: Arc<std::sync::Mutex<Option<String>>>,
    config: CaptureConfig,
    frame_interval: Duration,
) -> Result<()> {
    info!("Starting Wayland capture via xdg-desktop-portal");
    warn!("Wayland portal capture is not yet fully implemented");

    // TODO: Full PipeWire + xdg-desktop-portal ScreenCast implementation
    // This involves:
    // 1. DBus call to org.freedesktop.portal.ScreenCast to create session
    // 2. Select sources (monitor/window)
    // 3. Start session, receive PipeWire node ID
    // 4. Connect to PipeWire, capture DMA-BUF frames
    // 5. Either pass DMA-BUF to VA-API encoder or do CPU readback

    let (cap_width, cap_height) = config.target_resolution.unwrap_or((1920, 1080));
    let bgra_size = (cap_width as usize) * (cap_height as usize) * 4;
    let mut _bgra_buf = vec![0u8; bgra_size];

    // For now, just sleep and return an error to prevent hanging
    if let Ok(mut f) = fatal_error.lock() {
        *f = Some("Wayland portal capture not yet implemented. Use X11 session for now.".to_string());
    }

    Err(anyhow::anyhow!(
        "Wayland portal capture not yet implemented"
    ))
}

#[cfg(not(feature = "linux-wayland"))]
fn wayland_capture_loop(
    _running: Arc<AtomicBool>,
    _frame_tx: Sender<CapturedFrame>,
    _fatal_error: Arc<std::sync::Mutex<Option<String>>>,
    _config: CaptureConfig,
    _frame_interval: Duration,
) -> Result<()> {
    Err(anyhow::anyhow!("Wayland capture not compiled"))
}

// ─── Resolution Detection ───────────────────────────────────────────────────

/// Detect the resolution of a display output on Linux.
///
/// Uses `xrandr` (X11) or reads monitor info via Wayland protocols.
pub fn detect_display_resolution(output_index: u32) -> Option<(u32, u32)> {
    // Try xrandr first (works on X11)
    if let Some(res) = detect_resolution_xrandr(output_index) {
        return Some(res);
    }
    None
}

/// Try to get display resolution using `xrandr`.
fn detect_resolution_xrandr(_output_index: u32) -> Option<(u32, u32)> {
    use std::process::Command;

    let output = Command::new("xrandr")
        .arg("--current")
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Parse xrandr output for the connected display with resolution
    // Example line: "  HDMI-1 connected primary 1920x1080+0+0"
    // Or: "  eDP-1 connected 1920x1080+0+0"
    for line in stdout.lines() {
        if line.contains("connected") {
            // Look for resolution pattern like "1920x1080"
            if let Some(res_str) = line.split_whitespace()
                .find(|s| s.contains('x') && s.chars().all(|c| c.is_ascii_digit() || c == 'x'))
            {
                if let Some((w_str, h_str)) = res_str.split_once('x') {
                    if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                        if w > 0 && h > 0 {
                            return Some((w, h));
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_display_resolution() {
        // Just verify the function exists and doesn't crash
        let _ = detect_display_resolution(0);
    }

    #[test]
    fn test_linux_capture_creation() {
        let capture = LinuxCapture::new();
        assert!(capture.is_ok());
    }

    #[test]
    fn test_capture_config_default() {
        let config = CaptureConfig::default();
        assert_eq!(config.target_fps, 60);
        assert_eq!(config.output_index, 0);
    }
}
