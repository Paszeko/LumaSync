//! Windows user-level startup registration (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

use super::to_wide_null;

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "LumaSync";

struct RegGuard(HKEY);

impl Drop for RegGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was opened via `RegOpenKeyExW`.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

/// Returns `true` if `LumaSync` is registered under `HKCU\...\Run`.
pub fn is_enabled() -> bool {
    let key_w = to_wide_null(RUN_KEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: Null-terminated registry key path.
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status != ERROR_SUCCESS || hkey.is_null() {
        return false;
    }
    let guard = RegGuard(hkey);

    let val_w = to_wide_null(VALUE_NAME);
    let mut reg_type: u32 = 0;
    let mut size: u32 = 0;
    // SAFETY: Queries size/existence only (`lpData == null`).
    let q = unsafe {
        RegQueryValueExW(
            guard.0,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    q == ERROR_SUCCESS && reg_type == REG_SZ && size > 2
}

/// Enables or disables starting LumaSync automatically on Windows sign-in.
pub fn set_enabled(enable: bool) -> Result<(), String> {
    let key_w = to_wide_null(RUN_KEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: Null-terminated registry key path.
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_w.as_ptr(), 0, KEY_WRITE, &mut hkey) };
    if status != ERROR_SUCCESS || hkey.is_null() {
        return Err(format!("Failed to open HKCU Run key: {status}"));
    }
    let guard = RegGuard(hkey);
    let val_w = to_wide_null(VALUE_NAME);

    if !enable {
        // SAFETY: Deletes `LumaSync` value if present.
        let del = unsafe { RegDeleteValueW(guard.0, val_w.as_ptr()) };
        if del == ERROR_SUCCESS || del == 2 {
            return Ok(());
        }
        return Err(format!("RegDeleteValueW failed: {del}"));
    }

    let exe =
        std::env::current_exe().map_err(|e| format!("Failed to resolve current exe path: {e}"))?;
    let quoted = format!("\"{}\"", exe.display());
    let wide = to_wide_null(&quoted);
    let byte_len = (wide.len() * std::mem::size_of::<u16>()) as u32;

    // SAFETY: `wide` is NUL-terminated UTF-16 `REG_SZ` payload with exact `byte_len`.
    let set = unsafe {
        RegSetValueExW(
            guard.0,
            val_w.as_ptr(),
            0,
            REG_SZ,
            wide.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if set == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("RegSetValueExW failed: {set}"))
    }
}
