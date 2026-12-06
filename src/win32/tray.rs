//! System Tray icon (`Shell_NotifyIconW`), dynamic telemetry tooltip, and context menu.

use std::path::Path;

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    HICON, HMENU, ICONINFO, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    PostMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TrackPopupMenuEx, WM_NULL,
};

use crate::config::ThemeMode;
use crate::engine::{BlueLightMode, DdcMode, EngineDecision, Theme};

use super::WM_APP_TRAY;
use super::ddc::{DdcStatus, DisplayDdcSnapshot};
use super::to_wide_null;

const TRAY_ICON_ID: u32 = 1;

/// Context menu command IDs.
pub const CMD_THEME_AUTO: u32 = 1001;
pub const CMD_THEME_LIGHT: u32 = 1002;
pub const CMD_THEME_DARK: u32 = 1003;

pub const CMD_BLUE_ACTIVE: u32 = 1010;
pub const CMD_BLUE_PAUSE_1H: u32 = 1011;
pub const CMD_BLUE_PAUSE_DAWN: u32 = 1012;
pub const CMD_BLUE_DISABLED: u32 = 1013;

pub const CMD_DDC_AUTO: u32 = 1020;
pub const CMD_DDC_PAUSE_1H: u32 = 1021;
pub const CMD_DDC_DISABLED: u32 = 1022;
pub const CMD_DDC_CALIBRATE_CURRENT: u32 = 1023;

pub const CMD_REFRESH_ALL: u32 = 1030;
pub const CMD_OPEN_CONFIG: u32 = 1031;
pub const CMD_RELOAD_CONFIG: u32 = 1032;
pub const CMD_TOGGLE_AUTOSTART: u32 = 1033;
pub const CMD_DETECT_LOCATION: u32 = 1034;
pub const CMD_EXIT: u32 = 1099;

/// Holds the active tray icon handles and cleans them up deterministically on `Drop`.
pub struct TrayHandle {
    hwnd: HWND,
    hicon: HICON,
    added: bool,
}

impl TrayHandle {
    pub fn new(hwnd: HWND) -> Self {
        let hicon = create_sun_moon_icon();
        let mut tray = Self {
            hwnd,
            hicon,
            added: false,
        };
        tray.add_or_update("LumaSync: Initializing...", false);
        tray
    }

    pub fn update_tooltip(&mut self, tooltip: &str) {
        self.add_or_update(tooltip, true);
    }

    pub fn readd_after_explorer_restart(&mut self, tooltip: &str) {
        self.added = false;
        self.add_or_update(tooltip, false);
    }

    fn add_or_update(&mut self, tooltip: &str, modify: bool) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.hicon,
            ..Default::default()
        };
        write_wide_fixed(&mut nid.szTip, tooltip);

        let msg = if modify && self.added {
            NIM_MODIFY
        } else {
            NIM_ADD
        };
        // SAFETY: `nid` has valid `cbSize`, `hWnd`, and NUL-terminated `szTip`.
        let ok = unsafe { Shell_NotifyIconW(msg, &nid) };
        if ok != 0 {
            self.added = true;
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_ICON_ID,
                ..Default::default()
            };
            // SAFETY: Removes tray icon identified by `(hWnd, uID)`.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.remove();
        if !self.hicon.is_null() {
            // SAFETY: `self.hicon` was created via `CreateIconIndirect`.
            unsafe {
                DestroyIcon(self.hicon);
            }
            self.hicon = std::ptr::null_mut();
        }
    }
}

struct MenuGuard(HMENU);

impl Drop for MenuGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a popup menu created by `CreatePopupMenu`.
            unsafe {
                DestroyMenu(self.0);
            }
        }
    }
}

/// Formats the System Tray telemetry tooltip (clamped to Win32's 127-char limit).
pub fn format_tray_tooltip(
    decision: &EngineDecision,
    ddc_statuses: &[(String, DisplayDdcSnapshot)],
) -> String {
    let theme_str = match decision.theme {
        Theme::Light => "Light",
        Theme::Dark => "Dark",
    };
    let kelvin_str = if decision.blue_light_paused {
        format!("{}K (Paused)", decision.target_kelvin)
    } else {
        format!("{}K", decision.target_kelvin)
    };

    let total = ddc_statuses.len();
    let supported: Vec<u8> = ddc_statuses
        .iter()
        .filter_map(|(_, s)| match s.status {
            DdcStatus::Supported { last_percent, .. } => Some(last_percent),
            _ => None,
        })
        .collect();

    let ddc_str = if !decision.ddc_active {
        "DDC: Paused".to_string()
    } else if total == 0 {
        "DDC: 0/0".to_string()
    } else if supported.is_empty() {
        format!("DDC: 0/{total}")
    } else {
        let sum: u32 = supported.iter().map(|&v| u32::from(v)).sum();
        let avg = (sum / supported.len() as u32) as u8;
        format!("DDC: {}/{} ({avg}%)", supported.len(), total)
    };

    let full = format!(
        "LumaSync: {theme_str} ({}, ~{:.0} lx) | {kelvin_str} | {ddc_str}",
        decision.theme_reason.label(),
        decision.estimated_lux.max(0.0)
    );
    full.chars().take(127).collect()
}

/// Displays the tray context menu at the cursor position and returns the selected command ID.
#[allow(clippy::too_many_arguments)]
pub fn show_context_menu(
    hwnd: HWND,
    decision: &EngineDecision,
    location_label: &str,
    pause_reason: Option<&str>,
    theme_mode: ThemeMode,
    blue_mode: BlueLightMode,
    ddc_mode: DdcMode,
    ddc_statuses: &[(String, DisplayDdcSnapshot)],
    autostart_enabled: bool,
) -> Option<u32> {
    // SAFETY: Creates native Win32 popup menus.
    let root_raw = unsafe { CreatePopupMenu() };
    if root_raw.is_null() {
        return None;
    }
    let root = MenuGuard(root_raw);

    let theme_label = match decision.theme {
        Theme::Light => "Light",
        Theme::Dark => "Dark",
    };
    let header = format!(
        "{} ({}, ~{:.0} lx, sun {:.1}°) | {}K",
        theme_label,
        decision.theme_reason.label(),
        decision.estimated_lux.max(0.0),
        decision.solar_elevation_deg,
        decision.target_kelvin
    );
    append_grayed(root.0, &header);
    append_grayed(root.0, &format!("Location: {location_label}"));
    if let Some(reason) = pause_reason {
        append_grayed(root.0, &format!("Auto-Paused: {reason}"));
    }

    for (idx, (_, snap)) in ddc_statuses.iter().enumerate() {
        let line = format!(
            "Monitor {}: {} — {}",
            idx + 1,
            snap.friendly_name,
            snap.status.short_label()
        );
        append_grayed(root.0, &line);
    }
    if ddc_statuses.is_empty() {
        append_grayed(root.0, "Monitors: Detecting...");
    }

    append_separator(root.0);

    // Theme submenu
    let theme_menu_raw = unsafe { CreatePopupMenu() };
    if !theme_menu_raw.is_null() {
        append_checked(
            theme_menu_raw,
            CMD_THEME_AUTO,
            "Auto (Weather + Sun)",
            theme_mode == ThemeMode::Auto,
        );
        append_checked(
            theme_menu_raw,
            CMD_THEME_LIGHT,
            "Force Light",
            theme_mode == ThemeMode::ForceLight,
        );
        append_checked(
            theme_menu_raw,
            CMD_THEME_DARK,
            "Force Dark",
            theme_mode == ThemeMode::ForceDark,
        );
        append_submenu(root.0, theme_menu_raw, "Theme");
    }

    // Blue Light submenu
    let blue_menu_raw = unsafe { CreatePopupMenu() };
    if !blue_menu_raw.is_null() {
        append_checked(
            blue_menu_raw,
            CMD_BLUE_ACTIVE,
            "Active",
            matches!(blue_mode, BlueLightMode::Active),
        );
        append_checked(
            blue_menu_raw,
            CMD_BLUE_PAUSE_1H,
            "Pause 1h",
            matches!(blue_mode, BlueLightMode::PausedUntil(_)),
        );
        append_checked(
            blue_menu_raw,
            CMD_BLUE_PAUSE_DAWN,
            "Pause until Dawn",
            matches!(blue_mode, BlueLightMode::PausedUntilDawn),
        );
        append_checked(
            blue_menu_raw,
            CMD_BLUE_DISABLED,
            "Disabled",
            matches!(blue_mode, BlueLightMode::Disabled),
        );
        append_submenu(root.0, blue_menu_raw, "Blue Light");
    }

    // DDC/CI Brightness submenu
    let ddc_menu_raw = unsafe { CreatePopupMenu() };
    if !ddc_menu_raw.is_null() {
        append_checked(
            ddc_menu_raw,
            CMD_DDC_AUTO,
            "Auto",
            matches!(ddc_mode, DdcMode::Auto),
        );
        append_checked(
            ddc_menu_raw,
            CMD_DDC_PAUSE_1H,
            "Pause 1h",
            matches!(ddc_mode, DdcMode::PausedUntil(_)),
        );
        append_checked(
            ddc_menu_raw,
            CMD_DDC_DISABLED,
            "Disabled",
            matches!(ddc_mode, DdcMode::Disabled),
        );
        append_separator(ddc_menu_raw);
        append_item(
            ddc_menu_raw,
            CMD_DDC_CALIBRATE_CURRENT,
            "Use Current Brightness as Day Max (100%)",
        );
        append_submenu(root.0, ddc_menu_raw, "DDC/CI Brightness");
    }

    append_separator(root.0);
    append_item(
        root.0,
        CMD_REFRESH_ALL,
        "Refresh Weather && Re-detect Monitors",
    );
    append_item(root.0, CMD_DETECT_LOCATION, "Detect Location (IP)");
    append_item(root.0, CMD_OPEN_CONFIG, "Open config.toml");
    append_item(root.0, CMD_RELOAD_CONFIG, "Reload Config");
    append_checked(
        root.0,
        CMD_TOGGLE_AUTOSTART,
        "Start with Windows",
        autostart_enabled,
    );
    append_separator(root.0);
    append_item(root.0, CMD_EXIT, "Exit");

    let mut pt = POINT::default();
    // SAFETY: Standard Win32 tray menu sequence: SetForegroundWindow -> TrackPopupMenuEx -> PostMessage(WM_NULL).
    unsafe {
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            root.0,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        if cmd > 0 { Some(cmd as u32) } else { None }
    }
}

/// Opens `config.toml` in the user's default editor via `ShellExecuteW`.
pub fn open_file_in_shell(path: &Path) {
    let verb = to_wide_null("open");
    let file = to_wide_null(&path.to_string_lossy());
    // SAFETY: Null-terminated verb and path strings.
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
    }
}

fn append_grayed(menu: HMENU, label: &str) {
    let w = to_wide_null(label);
    // SAFETY: Valid menu handle and NUL-terminated UTF-16 string.
    unsafe {
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, w.as_ptr());
    }
}

fn append_item(menu: HMENU, id: u32, label: &str) {
    let w = to_wide_null(label);
    // SAFETY: Valid menu handle and NUL-terminated UTF-16 string.
    unsafe {
        AppendMenuW(menu, MF_STRING, id as usize, w.as_ptr());
    }
}

fn append_checked(menu: HMENU, id: u32, label: &str, checked: bool) {
    let w = to_wide_null(label);
    let flag = if checked { MF_CHECKED } else { MF_UNCHECKED };
    // SAFETY: Valid menu handle and NUL-terminated UTF-16 string.
    unsafe {
        AppendMenuW(menu, MF_STRING | flag, id as usize, w.as_ptr());
    }
}

fn append_submenu(parent: HMENU, child: HMENU, label: &str) {
    let w = to_wide_null(label);
    // SAFETY: Ownership of `child` transfers to `parent` upon AppendMenuW(MF_POPUP).
    unsafe {
        AppendMenuW(parent, MF_POPUP, child as usize, w.as_ptr());
    }
}

fn append_separator(menu: HMENU) {
    // SAFETY: Valid menu handle.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    }
}

fn write_wide_fixed(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let max_units = dst.len().saturating_sub(1);
    for (i, u) in text.encode_utf16().take(max_units).enumerate() {
        dst[i] = u;
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an HBITMAP created via `CreateBitmap`.
            unsafe {
                DeleteObject(self.0);
            }
        }
    }
}

/// Generates an embedded 16x16 RGBA tray icon (warm sun-gold & twilight-indigo disc)
/// with zero external `.ico` file dependencies.
fn create_sun_moon_icon() -> HICON {
    const W: usize = 16;
    const H: usize = 16;
    let mut bgra = [0u8; W * H * 4];
    let mut mask = [0xFFu8; (W / 8) * H];

    for y in 0..H {
        for x in 0..W {
            let dx = x as f64 - 7.5;
            let dy = y as f64 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * W + x) * 4;
            if dist <= 6.2 {
                // Split sun/moon contrast along diagonal
                let is_sun = (x + y) <= 15;
                if is_sun {
                    // Warm amber-gold (BGRA)
                    bgra[idx] = 45;
                    bgra[idx + 1] = 195;
                    bgra[idx + 2] = 255;
                    bgra[idx + 3] = 255;
                } else {
                    // Deep slate-indigo (BGRA)
                    bgra[idx] = 175;
                    bgra[idx + 1] = 95;
                    bgra[idx + 2] = 55;
                    bgra[idx + 3] = 255;
                }
                let byte_idx = y * 2 + (x / 8);
                mask[byte_idx] &= !(1u8 << (7 - (x % 8)));
            }
        }
    }

    // SAFETY: Valid 32-bpp BGRA pixel buffer and 1-bpp AND mask.
    let color_bmp = unsafe { CreateBitmap(W as i32, H as i32, 1, 32, bgra.as_ptr().cast()) };
    let mask_bmp = unsafe { CreateBitmap(W as i32, H as i32, 1, 1, mask.as_ptr().cast()) };
    let _cg = BitmapGuard(color_bmp);
    let _mg = BitmapGuard(mask_bmp);

    if color_bmp.is_null() || mask_bmp.is_null() {
        return std::ptr::null_mut();
    }

    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    // SAFETY: `info` references valid bitmaps which `CreateIconIndirect` copies.
    unsafe { CreateIconIndirect(&info) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ThemeReason;

    #[test]
    fn tray_tooltip_matches_telemetry_format_and_bounds() {
        let decision = EngineDecision {
            theme: Theme::Dark,
            theme_reason: ThemeReason::OvercastDark,
            target_kelvin: 5800,
            should_apply_kelvin: false,
            global_brightness_pct: 45,
            brightness_factor: 0.43,
            ddc_active: true,
            blue_light_paused: false,
            estimated_lux: 2400.0,
            solar_elevation_deg: 22.0,
        };
        let ddc = vec![
            (
                "m1".to_string(),
                DisplayDdcSnapshot {
                    friendly_name: "Dell 1".to_string(),
                    status: DdcStatus::Supported {
                        current_vcp: 45,
                        max_vcp: 100,
                        last_percent: 45,
                    },
                },
            ),
            (
                "m2".to_string(),
                DisplayDdcSnapshot {
                    friendly_name: "Dell 2".to_string(),
                    status: DdcStatus::Supported {
                        current_vcp: 45,
                        max_vcp: 100,
                        last_percent: 45,
                    },
                },
            ),
        ];

        let tip = format_tray_tooltip(&decision, &ddc);
        assert_eq!(
            tip,
            "LumaSync: Dark (Overcast, ~2400 lx) | 5800K | DDC: 2/2 (45%)"
        );
        assert!(tip.encode_utf16().count() <= 127);
    }
}
