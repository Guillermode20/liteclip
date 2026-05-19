//! Audio device info stub (Linux)
//!
//! On Linux, we don't have WASAPI, so we return empty device lists.
//! Audio device enumeration is done via PipeWire or PulseAudio.

/// Stub: returns empty device list on Linux.
pub fn list_capture_devices() -> Vec<(String, String)> {
    Vec::new()
}

/// Stub: returns empty device list on Linux.
pub fn list_render_devices() -> Vec<(String, String)> {
    Vec::new()
}

/// Stub: log all capture devices (no-op on Linux).
pub fn log_all_capture_devices(_enumerator: &()) {
    // No-op on Linux
}

/// Stub: log all render devices (no-op on Linux).
pub fn log_all_render_devices(_enumerator: &()) {
    // No-op on Linux
}

/// Stub: log device info (no-op on Linux).
pub fn log_device(_label: &str, _device: &()) {
    // No-op on Linux
}
