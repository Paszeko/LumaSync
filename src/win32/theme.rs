//! Windows 10/11 Dark/Light theme switching via HKCU Personalize registry keys,
//! `WM_SETTINGCHANGE` ("ImmersiveColorSet") broadcast, and optional wallpaper switch.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE,
    SendMessageTimeoutW, SystemParametersInfoW, WM_SETTINGCHANGE,
};

use super::to_wide_null;
use crate::config::ThemeConfig;
use crate::engine::Theme;

const PERSONALIZE_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an open HKEY from RegOpenKeyExW.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

fn read_dword(hkey: HKEY, value_name: &[u16]) -> Option<u32> {
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let mut reg_type: u32 = 0;
    // SAFETY: `hkey` is open for KEY_READ; `data` buffer matches `size`.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            (&mut data as *mut u32).cast::<u8>(),
            &mut size,
        )
    };
    if status == ERROR_SUCCESS && reg_type == REG_DWORD && size == 4 {
        Some(data)
    } else {
        None
    }
}

fn write_dword(hkey: HKEY, value_name: &[u16], value: u32) -> Result<(), u32> {
    let bytes = value.to_le_bytes();
    // SAFETY: `hkey` is open for KEY_WRITE; `bytes` is 4-byte REG_DWORD payload.
    let status = unsafe {
        RegSetValueExW(
            hkey,
            value_name.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(status)
    }
}

/// Reads the current Windows Dark/Light theme from HKCU Personalize so startup
/// during an overcast day does not briefly flash Light Mode while debouncing.
pub fn read_current_windows_theme(cfg: &ThemeConfig) -> Option<Theme> {
    if !cfg.affect_apps && !cfg.affect_system {
        return None;
    }

    let key_wide = to_wide_null(PERSONALIZE_KEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: `key_wide` is null-terminated; opens user-level HKCU Personalize key read-only.
    let open_status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_wide.as_ptr(), 0, KEY_READ, &mut hkey) };
    if open_status != ERROR_SUCCESS || hkey.is_null() {
        return None;
    }
    let guard = RegKeyGuard(hkey);

    let val_name = if cfg.affect_apps {
        to_wide_null("AppsUseLightTheme")
    } else {
        to_wide_null("SystemUsesLightTheme")
    };
    read_dword(guard.0, &val_name).map(|v| if v != 0 { Theme::Light } else { Theme::Dark })
}

/// Applies Windows Apps/System Dark or Light theme if needed, broadcasts
/// `ImmersiveColorSet`, and optionally updates desktop wallpaper.
pub fn apply_windows_theme(
    theme: Theme,
    cfg: &ThemeConfig,
    force_wallpaper: bool,
) -> Result<bool, String> {
    if !cfg.affect_apps && !cfg.affect_system && !force_wallpaper {
        return Ok(false);
    }

    let mut changed = false;

    if cfg.affect_apps || cfg.affect_system {
        let key_wide = to_wide_null(PERSONALIZE_KEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: `key_wide` is null-terminated; opens user-level HKCU Personalize key.
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_wide.as_ptr(),
                0,
                KEY_READ | KEY_WRITE,
                &mut hkey,
            )
        };
        if open_status != ERROR_SUCCESS || hkey.is_null() {
            return Err(format!("RegOpenKeyExW Personalize failed: {open_status}"));
        }
        let guard = RegKeyGuard(hkey);

        let desired_dword: u32 = match theme {
            Theme::Light => 1,
            Theme::Dark => 0,
        };

        if cfg.affect_apps {
            let apps_name = to_wide_null("AppsUseLightTheme");
            if read_dword(guard.0, &apps_name) != Some(desired_dword) {
                write_dword(guard.0, &apps_name, desired_dword)
                    .map_err(|e| format!("Failed writing AppsUseLightTheme: {e}"))?;
                changed = true;
            }
        }

        if cfg.affect_system {
            let sys_name = to_wide_null("SystemUsesLightTheme");
            if read_dword(guard.0, &sys_name) != Some(desired_dword) {
                write_dword(guard.0, &sys_name, desired_dword)
                    .map_err(|e| format!("Failed writing SystemUsesLightTheme: {e}"))?;
                changed = true;
            }
        }

        if changed {
            let immersive = to_wide_null("ImmersiveColorSet");
            let mut _result: usize = 0;
            // SAFETY: Broadcasts null-terminated L"ImmersiveColorSet" with SMTO_ABORTIFHUNG.
            unsafe {
                SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    0,
                    immersive.as_ptr() as isize,
                    SMTO_ABORTIFHUNG,
                    5_000,
                    &mut _result,
                );
            }
        }
    }

    if changed || force_wallpaper {
        let wallpaper = match theme {
            Theme::Light => cfg.light_wallpaper.trim(),
            Theme::Dark => cfg.dark_wallpaper.trim(),
        };
        if !wallpaper.is_empty() {
            if std::path::Path::new(wallpaper).exists() {
                let wp_wide = to_wide_null(wallpaper);
                // SAFETY: `wp_wide` is a valid null-terminated path for SPI_SETDESKWALLPAPER.
                let ok = unsafe {
                    SystemParametersInfoW(
                        SPI_SETDESKWALLPAPER,
                        0,
                        wp_wide.as_ptr().cast::<c_void>() as *mut c_void,
                        SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
                    )
                };
                if ok == 0 {
                    log::warn!("Failed to set wallpaper to {wallpaper}");
                }
            } else {
                log::warn!("Configured wallpaper path does not exist: {wallpaper}");
            }
        }
    }

    Ok(changed)
}
