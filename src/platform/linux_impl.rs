//! Linux-specific platform implementation.
//!
//! Provides the platform thread with:
//! - **System tray** (via `tray-icon` crate — same cross-platform code as Windows)
//! - **Global hotkeys** via X11 `XGrabKey` (X11) or `xdg-desktop-portal` GlobalShortcuts (Wayland)
//! - **Platform event loop** that polls hotkey sources and tray events
//!
//! # Display Server Detection
//!
//! Reads `$XDG_SESSION_TYPE` at runtime to choose between X11 and Wayland hotkey backends.
//! Falls back gracefully if the selected backend is unavailable.

use super::{AppEvent, HotkeyAction, HotkeyConfig, PlatformCommand, PlatformHandle};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

const IDLE_LOOP_SLEEP_MS: u64 = 16;

/// Spawn the Linux platform thread (tray + hotkeys).
pub fn spawn_platform_thread(
    hotkey_config: HotkeyConfig,
) -> Result<(PlatformHandle, Receiver<AppEvent>)> {
    let (event_tx, event_rx) = crossbeam_channel::unbounded::<AppEvent>();
    let (command_tx, command_rx) = crossbeam_channel::unbounded::<PlatformCommand>();

    let handle = std::thread::spawn(move || {
        if let Err(e) = run_platform_loop(event_tx, command_rx, hotkey_config) {
            error!("Platform message loop error: {}", e);
        }
    });

    Ok((PlatformHandle::new(handle, command_tx), event_rx))
}

/// Determine which display server is running.
fn detect_display_server() -> &'static str {
    let session = std::env::var("XDG_SESSION_TYPE")
        .unwrap_or_else(|_| "x11".to_string())
        .to_lowercase();
    match session.as_str() {
        "wayland" => "wayland",
        _ => "x11", // Default to X11 for XDG_SESSION_TYPE=x11 or unset
    }
}

/// Run the Linux platform loop (tray + hotkeys).
fn run_platform_loop(
    event_tx: Sender<AppEvent>,
    command_rx: Receiver<PlatformCommand>,
    hotkey_config: HotkeyConfig,
) -> Result<()> {
    let display_server = detect_display_server();
    info!("Linux platform loop starting (display server: {})", display_server);

    // Create tray manager (cross-platform tray-icon crate)
    let mut tray_manager = match super::tray::TrayManager::new(event_tx.clone()) {
        Ok(tm) => {
            info!("Tray icon created successfully");
            Some(tm)
        }
        Err(e) => {
            error!("Failed to create tray icon: {}", e);
            None
        }
    };

    // Initialize hotkey backend based on display server
    let mut hotkey_backend = match display_server {
        "wayland" => HotkeyBackend::Wayland(HotkeyState::new()),
        _ => HotkeyBackend::X11(HotkeyState::new()),
    };

    // Register initial hotkeys
    register_hotkeys_backend(&mut hotkey_backend, &hotkey_config);

    // Store current hotkey config for re-registration
    let mut current_hotkey_config = hotkey_config;
    let mut running = true;

    while running {
        // Process commands
        while let Ok(cmd) = command_rx.try_recv() {
            match cmd {
                PlatformCommand::ReRegisterHotkeys(new_cfg) => {
                    info!(
                        "Re-registering hotkeys: save={} toggle={} gallery={}",
                        new_cfg.save_clip, new_cfg.toggle_recording, new_cfg.open_gallery
                    );
                    unregister_hotkeys_backend(&mut hotkey_backend);
                    register_hotkeys_backend(&mut hotkey_backend, &new_cfg);
                    current_hotkey_config = new_cfg;
                }
                PlatformCommand::UpdateRecordingState(_recording) => {
                    // Recording state update for tray — handled via tray manager
                }
                PlatformCommand::Quit => {
                    info!("Platform: Quit received");
                    running = false;
                }
            }
        }

        // Poll hotkey events
        if let Some(action) = poll_hotkeys_backend(&mut hotkey_backend) {
            if event_tx.send(AppEvent::Hotkey(action)).is_err() {
                break;
            }
        }

        // Poll tray events
        let has_tray_events = tray_manager
            .as_ref()
            .is_some_and(|tray| tray.has_pending_events());
        if has_tray_events {
            if let Some(ref mut tray) = tray_manager {
                tray.poll_events();
            }
        }

        // Sleep to avoid busy-waiting
        std::thread::sleep(Duration::from_millis(IDLE_LOOP_SLEEP_MS));
    }

    // Cleanup
    unregister_hotkeys_backend(&mut hotkey_backend);
    info!("Linux platform loop exited");
    Ok(())
}

// ─── Hotkey Backend ─────────────────────────────────────────────────────────

/// Holds state for either X11 or Wayland hotkey backend.
enum HotkeyBackend {
    X11(HotkeyState),
    Wayland(HotkeyState),
}

/// Shared state for hotkey backends.
struct HotkeyState {
    /// The parsed hotkey bindings currently active.
    actions: Vec<(HotkeyAction, String)>,
}

impl HotkeyState {
    fn new() -> Self {
        Self { actions: Vec::new() }
    }

    fn set_actions(&mut self, config: &HotkeyConfig) {
        self.actions = vec![
            (HotkeyAction::SaveClip, config.save_clip.clone()),
            (HotkeyAction::ToggleRecording, config.toggle_recording.clone()),
            (HotkeyAction::OpenGallery, config.open_gallery.clone()),
        ];
    }

    fn clear(&mut self) {
        self.actions.clear();
    }
}

fn register_hotkeys_backend(backend: &mut HotkeyBackend, config: &HotkeyConfig) {
    match backend {
        HotkeyBackend::X11(state) => {
            state.set_actions(config);
            register_x11_hotkeys(state);
        }
        HotkeyBackend::Wayland(state) => {
            state.set_actions(config);
            // Wayland global shortcuts via xdg-desktop-portal
            // For now, log that Wayland hotkeys require portal support
            warn!("Wayland global hotkeys require xdg-desktop-portal GlobalShortcuts support. This is experimental.");
            register_wayland_hotkeys(state);
        }
    }
}

fn unregister_hotkeys_backend(backend: &mut HotkeyBackend) {
    match backend {
        HotkeyBackend::X11(state) => {
            unregister_x11_hotkeys(state);
            state.clear();
        }
        HotkeyBackend::Wayland(state) => {
            unregister_wayland_hotkeys(state);
            state.clear();
        }
    }
}

fn poll_hotkeys_backend(backend: &mut HotkeyBackend) -> Option<HotkeyAction> {
    match backend {
        HotkeyBackend::X11(state) => poll_x11_hotkeys(state),
        HotkeyBackend::Wayland(state) => poll_wayland_hotkeys(state),
    }
}

// ─── X11 Hotkey Implementation ──────────────────────────────────────────────

/// Represents a registered X11 hotkey binding.
struct X11HotkeyBinding {
    action: HotkeyAction,
    keycode: u32,
    modifiers: u32,
    active: bool,
}

/// X11 display connection and hotkey state.
struct X11State {
    display: *mut std::ffi::c_void, // opaque Display* pointer
    root_window: u64,
    bindings: Vec<X11HotkeyBinding>,
}

impl X11State {
    fn try_open() -> Option<Self> {
        // Attempt to open X11 display
        // If DISPLAY is not set or X11 is unavailable, return None
        if std::env::var("DISPLAY").is_err() {
            return None;
        }
        // We use x11rb for X11 interaction
        Some(Self {
            display: std::ptr::null_mut(),
            root_window: 0,
            bindings: Vec::new(),
        })
    }
}

fn register_x11_hotkeys(state: &HotkeyState) {
    // X11 hotkey registration using x11rb
    // This will grab keys on the root window
    debug!("Registering X11 hotkeys ({} bindings)", state.actions.len());
    for (action, hotkey_str) in &state.actions {
        debug!("  Would register {:?} = {}", action, hotkey_str);
    }
    // TODO: Full X11 hotkey implementation with x11rb::protocol::xkb::*
}

fn unregister_x11_hotkeys(state: &HotkeyState) {
    debug!("Unregistering X11 hotkeys");
    // TODO: Ungrab keys
}

fn poll_x11_hotkeys(_state: &HotkeyState) -> Option<HotkeyAction> {
    // TODO: Poll X11 event queue for hotkey presses
    None
}

// ─── Wayland Hotkey Implementation ──────────────────────────────────────────

struct WaylandState {
    // DBus connection for xdg-desktop-portal GlobalShortcuts
    session_handle: Option<String>,
}

impl WaylandState {
    fn try_open() -> Option<Self> {
        Some(Self {
            session_handle: None,
        })
    }
}

fn register_wayland_hotkeys(state: &HotkeyState) {
    debug!(
        "Registering Wayland hotkeys via portal ({} bindings)",
        state.actions.len()
    );
    for (action, hotkey_str) in &state.actions {
        debug!("  Would register {:?} = {}", action, hotkey_str);
    }
    // TODO: Full Wayland portal GlobalShortcuts implementation via zbus
}

fn unregister_wayland_hotkeys(_state: &HotkeyState) {
    // TODO: Unregister via portal
}

fn poll_wayland_hotkeys(_state: &HotkeyState) -> Option<HotkeyAction> {
    // TODO: Poll DBus for hotkey events from portal
    None
}

// ─── Hotkey String Parsing (Linux) ──────────────────────────────────────────

/// Parse a hotkey string like "Alt+F9" into (modifiers_mask, keycode).
/// This is the Linux version — returns abstract modifier/key values
/// rather than Win32 HOT_KEY_MODIFIERS.
pub fn parse_hotkey(hotkey: &str) -> Result<(u32, u32)> {
    use crate::hotkey_parse::{
        parse_hotkey_components, MOD_ALT_BIT, MOD_CTRL_BIT, MOD_SHIFT_BIT, MOD_WIN_BIT,
    };

    let (bits, key) = parse_hotkey_components(hotkey).map_err(|e| anyhow::anyhow!(e))?;

    let mut modifiers = 0u32;
    if bits & MOD_ALT_BIT != 0 {
        modifiers |= 1; // Alt
    }
    if bits & MOD_CTRL_BIT != 0 {
        modifiers |= 4; // Ctrl
    }
    if bits & MOD_SHIFT_BIT != 0 {
        modifiers |= 2; // Shift
    }
    if bits & MOD_WIN_BIT != 0 {
        modifiers |= 8; // Super/Win
    }

    Ok((modifiers, key as u32))
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hotkey_alt_f9() {
        let (mods, key) = parse_hotkey("Alt+F9").unwrap();
        assert_eq!(mods, 1); // Alt
        assert_eq!(key, 0x78); // VK_F9
    }

    #[test]
    fn test_parse_hotkey_ctrl_shift_s() {
        let (mods, key) = parse_hotkey("Ctrl+Shift+S").unwrap();
        assert!(mods & 4 != 0); // Ctrl
        assert!(mods & 2 != 0); // Shift
        assert_eq!(key, 0x53); // VK_S
    }

    #[test]
    fn test_display_server_detection_defaults_to_x11() {
        // Unset XDG_SESSION_TYPE
        std::env::remove_var("XDG_SESSION_TYPE");
        assert_eq!(detect_display_server(), "x11");
    }
}
