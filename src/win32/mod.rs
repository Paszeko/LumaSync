//! Native Windows 10/11 integration modules and shared Win32 helpers.

pub mod autostart;
pub mod ddc;
pub mod display_topology;
pub mod events;
pub mod gamma;
pub mod theme;
pub mod tray;

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;

/// Custom window messages posted from background worker threads or tray icon.
pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_DDC_STATUS: u32 = WM_APP + 2;
pub const WM_APP_WEATHER_READY: u32 = WM_APP + 3;
pub const WM_APP_LOCATION_READY: u32 = WM_APP + 5;
pub const WM_APP_DDC_CALIBRATED: u32 = WM_APP + 6;

/// Encodes a Rust `&str` into a null-terminated UTF-16 `Vec<u16>`.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes a null-terminated UTF-16 slice up to the first NUL code unit.
pub fn from_wide_null(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Returns the calling thread's Win32 last error code.
pub fn last_os_error() -> u32 {
    // SAFETY: Thread-local Win32 getter with no preconditions.
    unsafe { GetLastError() }
}
