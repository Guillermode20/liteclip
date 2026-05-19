//! Game/Application Detection
//!
//! Detects the currently focused application for organizing saved clips.
//!
//! ## Windows
//! Uses Win32 `GetForegroundWindow`, `GetWindowThreadProcessId`, etc.
//!
//! ## Linux
//! Polls `/proc/<pid>/comm` and `/proc/<pid>/exe` for the foreground app.
//! Uses `XGetInputFocus` (X11) or DBus portal (Wayland) to detect focus.

pub mod game;

pub use game::{DetectedApp, GameDetector};
