//! Game/Application Detection
//!
//! Detects the currently focused foreground application.
//!
//! ## Windows
//! Uses Win32 `GetForegroundWindow`, `GetWindowThreadProcessId`, `OpenProcess`,
//! `QueryFullProcessImageNameW`.
//!
//! ## Linux
//! Polls `/proc` for the foreground app via `XGetInputFocus` (X11) or
//! Window focus tracking (Wayland via portal).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;
use tracing::debug;

/// Information about a detected application (game or other).
///
/// Returned by [`GameDetector`] when querying the currently detected application.
#[derive(Debug, Clone, Default)]
pub struct DetectedApp {
    /// Display name of the detected application.
    pub name: String,
    /// Folder name for organizing saved clips.
    pub folder_name: String,
    /// Whether this is identified as a game.
    pub is_game: bool,
}

/// Game detector for identifying running games.
///
/// Periodically scans the foreground window and identifies if it's a game
/// based on known game executable names.
///
/// # Example
///
/// ```no_run
/// use liteclip::detection::GameDetector;
///
/// let detector = GameDetector::new();
/// detector.start();
///
/// // Later, check detection result
/// let app = detector.get_detected_app();
/// if app.is_game {
///     println!("Playing: {}", app.name);
/// }
/// ```
pub struct GameDetector {
    detected: Arc<RwLock<DetectedApp>>,
    running: Arc<AtomicBool>,
    join_handle: std::sync::Mutex<Option<thread::JoinHandle<()>>>,
}

impl Default for GameDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl GameDetector {
    pub fn new() -> Self {
        let detected = Arc::new(RwLock::new(DetectedApp {
            name: String::new(),
            folder_name: String::new(),
            is_game: false,
        }));

        Self {
            detected,
            running: Arc::new(AtomicBool::new(false)),
            join_handle: std::sync::Mutex::new(None),
        }
    }

    pub fn start(&self) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }

        let detected = self.detected.clone();
        let running = self.running.clone();

        let handle = thread::spawn(move || {
            debug!("Game detector thread started");
            let mut last_hwnd: u64 = 0;
            let mut last_detected: Option<DetectedApp> = None;
            let mut iteration: u64 = 0;
            const FORCE_REFRESH_INTERVAL: u64 = 60;

            while running.load(Ordering::SeqCst) {
                iteration = iteration.wrapping_add(1);
                let force_refresh = iteration % FORCE_REFRESH_INTERVAL == 0;

                if let Some(app) = detect_foreground_app() {
                    let hwnd_id = app.folder_name.len() as u64;
                    if hwnd_id == last_hwnd && !force_refresh {
                        if let Some(app) = last_detected.as_ref() {
                            if let Ok(mut g) = detected.write() {
                                *g = app.clone();
                            }
                        }
                    } else {
                        if let Ok(mut g) = detected.write() {
                            *g = app.clone();
                        }
                        last_detected = Some(app);
                        last_hwnd = hwnd_id;
                    }
                } else {
                    last_hwnd = 0;
                    last_detected = None;
                }

                thread::sleep(Duration::from_millis(500));
            }

            debug!("Game detector thread stopped");
        });

        if let Ok(mut guard) = self.join_handle.lock() {
            *guard = Some(handle);
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    pub fn get_detected_app(&self) -> DetectedApp {
        self.detected.read().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for GameDetector {
    fn drop(&mut self) {
        self.stop();
        if let Ok(mut guard) = self.join_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

// ─── Platform-specific detection ────────────────────────────────────────────

#[cfg(windows)]
fn detect_foreground_app() -> Option<DetectedApp> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    };

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }

        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }

        let mut process_id: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));

        if process_id == 0 {
            return None;
        }

        let exe_name = get_process_name_win32(process_id)?;
        let is_fullscreen = is_window_fullscreen_win32(hwnd);

        let folder_name = sanitize_folder_name(&exe_name);

        Some(DetectedApp {
            name: exe_name,
            folder_name,
            is_game: is_fullscreen,
        })
    }
}

#[cfg(windows)]
unsafe fn get_process_name_win32(process_id: u32) -> Option<String> {
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW};
    use windows::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;

    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()?;

    let mut buffer = [0u16; 260];
    let mut size = buffer.len() as u32;

    if QueryFullProcessImageNameW(
        handle,
        windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
        windows::core::PWSTR(buffer.as_mut_ptr()),
        &mut size,
    )
    .is_err()
    {
        return None;
    }

    let path = String::from_utf16_lossy(&buffer[..size as usize]);
    let name = std::path::Path::new(&path)
        .file_stem()?
        .to_string_lossy()
        .to_string();

    Some(name)
}

#[cfg(windows)]
unsafe fn is_window_fullscreen_win32(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let mut window_rect = RECT::default();
    if GetWindowRect(hwnd, &mut window_rect).is_err() {
        return false;
    }

    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut monitor_info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };

    if GetMonitorInfoW(monitor, &mut monitor_info).as_bool() {
        let monitor_rect = monitor_info.rcMonitor;

        let window_width = window_rect.right - window_rect.left;
        let window_height = window_rect.bottom - window_rect.top;
        let monitor_width = monitor_rect.right - monitor_rect.left;
        let monitor_height = monitor_rect.bottom - monitor_rect.top;

        window_width == monitor_width && window_height == monitor_height
    } else {
        false
    }
}

#[cfg(target_os = "linux")]
fn detect_foreground_app() -> Option<DetectedApp> {
    // On Linux, detect foreground app by reading /proc/<pid>/comm
    // where <pid> comes from the X11 focus window or Wayland portal.
    //
    // For now, use a simple heuristic: find the process with the highest
    // PID that owns a visible X11 window (X11) or the active application
    // via /proc. This is a simplified fallback.
    //
    // Full implementation would use XGetInputProperty(_NET_ACTIVE_WINDOW)
    // on X11 or the xdg-desktop-portal WindowState on Wayland.

    // Simplified: scan /proc for likely candidate processes
    let proc_dir = std::path::Path::new("/proc");
    if !proc_dir.exists() {
        return None;
    }

    // Read /proc/self/comm or similar to get process info
    // For a minimal version, check a few known apps
    if let Ok(entries) = std::fs::read_dir(proc_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Only numeric entries (PIDs)
            if let Ok(_pid) = name_str.parse::<u32>() {
                let comm_path = entry.path().join("comm");
                if let Ok(comm) = std::fs::read_to_string(comm_path) {
                    let comm = comm.trim().to_string();
                    if !comm.is_empty() && comm != "liteclip" {
                        let folder_name = sanitize_folder_name(&comm);
                        return Some(DetectedApp {
                            name: comm.clone(),
                            folder_name,
                            is_game: false, // Can't reliably detect games without X11/Wayland focus API
                        });
                    }
                }
            }
        }
    }
    None
}

fn sanitize_folder_name(name: &str) -> String {
    #[cfg(windows)]
    let invalid_chars = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    #[cfg(target_os = "linux")]
    let invalid_chars = ['/', '\0'];
    #[cfg(not(any(windows, target_os = "linux")))]
    let invalid_chars = ['/', '\0'];

    let mut result = String::with_capacity(name.len());

    for c in name.chars() {
        if invalid_chars.contains(&c) || c.is_control() {
            result.push('_');
        } else {
            result.push(c);
        }
    }

    if result.is_empty() {
        return "Unknown".to_string();
    }

    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_folder_name() {
        assert_eq!(sanitize_folder_name("Game"), "Game");
        assert_eq!(sanitize_folder_name(""), "Unknown");
        assert_eq!(sanitize_folder_name("  "), "Unknown");
    }

    #[test]
    fn test_game_detector_creation() {
        let detector = GameDetector::new();
        let app = detector.get_detected_app();
        assert_eq!(app.name, "");
        assert!(!app.is_game);
    }
}
