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
    GetSystemMetrics, HICON, HMENU, ICONINFO, MB_ICONINFORMATION, MB_OK, MF_CHECKED, MF_GRAYED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MessageBoxW, PostMessageW, SM_CXSMICON,
    SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TrackPopupMenuEx, WM_NULL,
};

use crate::config::{RoomLightMode, ThemeMode};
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
pub const CMD_BLUE_UNLOCK_GDI: u32 = 1014;

pub const CMD_DDC_AUTO: u32 = 1020;
pub const CMD_DDC_PAUSE_1H: u32 = 1021;
pub const CMD_DDC_DISABLED: u32 = 1022;
pub const CMD_DDC_CALIBRATE_CURRENT: u32 = 1023;
pub const CMD_DDC_CALIBRATE_NIGHT_MIN: u32 = 1024;
pub const CMD_DDC_SOFTWARE_DIM: u32 = 1025;

pub const CMD_ROOM_TOGGLE: u32 = 1040;
pub const CMD_ROOM_OFF: u32 = 1041;
pub const CMD_ROOM_WARM: u32 = 1042;
pub const CMD_ROOM_NEUTRAL: u32 = 1043;
pub const CMD_ROOM_AUTO_RESET: u32 = 1044;
pub const CMD_ROOM_SCHEDULE: u32 = 1045;

pub const CMD_REFRESH_ALL: u32 = 1030;
pub const CMD_OPEN_CONFIG: u32 = 1031;
pub const CMD_RELOAD_CONFIG: u32 = 1032;
pub const CMD_TOGGLE_AUTOSTART: u32 = 1033;
pub const CMD_DETECT_LOCATION: u32 = 1034;
pub const CMD_OPEN_LOG: u32 = 1035;
pub const CMD_OPEN_NIGHT_LIGHT: u32 = 1036;
pub const CMD_EXIT: u32 = 1099;

/// Holds the active tray icon handles and cleans them up deterministically on `Drop`.
pub struct TrayHandle {
    hwnd: HWND,
    hicon_default: HICON,
    hicon_warm: HICON,
    hicon_neutral: HICON,
    active_room_mode: RoomLightMode,
    added: bool,
}

impl TrayHandle {
    pub fn new(hwnd: HWND) -> Self {
        let hicon_default = create_tray_icon(RoomLightMode::Off);
        let hicon_warm = create_tray_icon(RoomLightMode::Warm);
        let hicon_neutral = create_tray_icon(RoomLightMode::Neutral);
        let mut tray = Self {
            hwnd,
            hicon_default,
            hicon_warm,
            hicon_neutral,
            active_room_mode: RoomLightMode::Off,
            added: false,
        };
        tray.add_or_update("LumaSync: Initializing...", false);
        tray
    }

    fn icon_for(&self, mode: RoomLightMode) -> HICON {
        let candidate = match mode {
            RoomLightMode::Off => self.hicon_default,
            RoomLightMode::Warm => self.hicon_warm,
            RoomLightMode::Neutral => self.hicon_neutral,
        };
        if !candidate.is_null() {
            candidate
        } else {
            self.hicon_default
        }
    }

    pub fn update_tooltip_and_icon(&mut self, tooltip: &str, room_mode: RoomLightMode) {
        self.active_room_mode = room_mode;
        self.add_or_update(tooltip, true);
    }

    pub fn readd_after_explorer_restart(&mut self, tooltip: &str, room_mode: RoomLightMode) {
        self.active_room_mode = room_mode;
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
            hIcon: self.icon_for(self.active_room_mode),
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
        for icon in [
            &mut self.hicon_default,
            &mut self.hicon_warm,
            &mut self.hicon_neutral,
        ] {
            if !icon.is_null() {
                // SAFETY: Each icon was created via `CreateIconIndirect`.
                unsafe {
                    DestroyIcon(*icon);
                }
                *icon = std::ptr::null_mut();
            }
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

/// Per-monitor telemetry row shown in the tray context menu.
pub struct MonitorTrayLine {
    pub friendly_name: String,
    pub kelvin_label: String,
    pub ddc_label: String,
}

/// Formats the System Tray telemetry tooltip (clamped to Win32's 127-char limit).
/// `partial_pause` is `Some((active_kelvin, paused_sdr_count, any_ddc_active))` when
/// per-monitor auto-pause has a mix of paused and active displays.
pub fn format_tray_tooltip(
    decision: &EngineDecision,
    ddc_statuses: &[(String, DisplayDdcSnapshot)],
    gdi_clamped_kelvin: Option<u32>,
    partial_pause: Option<(u32, usize, bool)>,
) -> String {
    let theme_str = match decision.theme {
        Theme::Light => "Light",
        Theme::Dark => "Dark",
    };
    let (kelvin_str, ddc_active_for_tip) = if let Some((active_k, paused_cnt, any_ddc_active)) =
        partial_pause
        && paused_cnt > 0
    {
        let k_text = if let Some(cap_k) = gdi_clamped_kelvin
            && cap_k > active_k
        {
            format!("{active_k}K(cap {cap_k}K) [{paused_cnt} paused]")
        } else {
            format!("{active_k}K [{paused_cnt} paused]")
        };
        (k_text, any_ddc_active)
    } else {
        let k_text = if decision.blue_light_paused {
            format!("{}K (Paused)", decision.target_kelvin)
        } else if let Some(cap_k) = gdi_clamped_kelvin
            && cap_k > decision.target_kelvin
        {
            format!("{}K(cap {}K)", decision.target_kelvin, cap_k)
        } else {
            format!("{}K", decision.target_kelvin)
        };
        (k_text, decision.ddc_active)
    };
    let room_str = match decision.room_light_mode.tooltip_tag() {
        Some(tag) => format!(" | [{tag}]"),
        None => String::new(),
    };

    let total = ddc_statuses.len();
    let supported: Vec<u8> = ddc_statuses
        .iter()
        .filter_map(|(_, s)| match s.status {
            DdcStatus::Supported { last_percent, .. } => Some(last_percent),
            _ => None,
        })
        .collect();

    let ddc_str = if !ddc_active_for_tip {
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
        "LumaSync: {theme_str} ({}, ~{:.0} lx) | {kelvin_str}{room_str} | {ddc_str}",
        decision.theme_reason.label(),
        decision.estimated_lux.max(0.0)
    );
    full.chars().take(127).collect()
}

/// Snapshot of runtime state displayed in the tray context menu.
pub struct TrayMenuState<'a> {
    pub decision: &'a EngineDecision,
    pub location_label: &'a str,
    pub weather_status_label: &'a str,
    pub pause_reason: Option<&'a str>,
    pub theme_mode: ThemeMode,
    pub room_mode: RoomLightMode,
    pub toggle_preset: RoomLightMode,
    pub room_auto_reset: bool,
    pub room_schedule_enabled: bool,
    pub room_schedule_label: &'a str,
    pub room_hotkey_label: Option<&'a str>,
    pub blue_mode: BlueLightMode,
    pub ddc_mode: DdcMode,
    pub software_dim_unsupported: bool,
    pub windows_night_light_active: bool,
    pub monitor_lines: &'a [MonitorTrayLine],
    pub autostart_enabled: bool,
    pub gdi_clamped_kelvin: Option<u32>,
    pub gdi_extended_range: bool,
}

/// Displays the tray context menu at the cursor position and returns the selected command ID.
pub fn show_context_menu(hwnd: HWND, st: &TrayMenuState<'_>) -> Option<u32> {
    // SAFETY: Creates native Win32 popup menus.
    let root_raw = unsafe { CreatePopupMenu() };
    if root_raw.is_null() {
        return None;
    }
    let root = MenuGuard(root_raw);

    let decision = st.decision;
    let theme_label = match decision.theme {
        Theme::Light => "Light",
        Theme::Dark => "Dark",
    };
    let kelvin_header = if !decision.blue_light_paused
        && let Some(cap_k) = st.gdi_clamped_kelvin
        && cap_k > decision.target_kelvin
    {
        format!("{}K (GDI cap {}K)", decision.target_kelvin, cap_k)
    } else {
        format!("{}K", decision.target_kelvin)
    };
    let room_header = match st.room_mode.tooltip_tag() {
        Some(tag) => format!(" | {tag}"),
        None => String::new(),
    };
    let header = format!(
        "LumaSync v{} — {} ({}, ~{:.0} lx, sun {:.1}°) | {}{}",
        env!("CARGO_PKG_VERSION"),
        theme_label,
        decision.theme_reason.label(),
        decision.estimated_lux.max(0.0),
        decision.solar_elevation_deg,
        kelvin_header,
        room_header
    );
    append_grayed(root.0, &header);
    append_grayed(
        root.0,
        &format!(
            "Location: {} • {}",
            st.location_label, st.weather_status_label
        ),
    );
    if st.windows_night_light_active {
        append_item(
            root.0,
            CMD_OPEN_NIGHT_LIGHT,
            "Warning: Windows Night Light is ON (Disable)...",
        );
    }
    if let Some(reason) = st.pause_reason {
        append_grayed(root.0, &format!("Auto-Paused: {reason}"));
    }

    for (idx, m) in st.monitor_lines.iter().enumerate() {
        let line = format!(
            "Monitor {}: {} — {} | {}",
            idx + 1,
            m.friendly_name,
            m.kelvin_label,
            m.ddc_label
        );
        append_grayed(root.0, &line);
    }
    if st.monitor_lines.is_empty() {
        append_grayed(root.0, "Monitors: Detecting...");
    }

    append_separator(root.0);

    // Quick 1-click Light Room Mode switch at the top of controls (with optional hotkey hint)
    let active_tag = if st.room_mode.is_lit() {
        st.room_mode.short_label()
    } else {
        st.toggle_preset.short_label()
    };
    let toggle_label = match st.room_hotkey_label {
        Some(hk) if !hk.is_empty() => format!("Light Room Mode ({active_tag})\t{hk}"),
        _ => format!("Light Room Mode ({active_tag})"),
    };
    append_checked(
        root.0,
        CMD_ROOM_TOGGLE,
        &toggle_label,
        st.room_mode.is_lit(),
    );

    // Room Lighting submenu
    let room_menu_raw = unsafe { CreatePopupMenu() };
    if !room_menu_raw.is_null() {
        append_checked(
            room_menu_raw,
            CMD_ROOM_OFF,
            "Dark Room (Auto / Lights Off)",
            st.room_mode == RoomLightMode::Off,
        );
        append_checked(
            room_menu_raw,
            CMD_ROOM_WARM,
            "Warm Light (2700–3000K)",
            st.room_mode == RoomLightMode::Warm,
        );
        append_checked(
            room_menu_raw,
            CMD_ROOM_NEUTRAL,
            "Neutral Light (3500–4500K)",
            st.room_mode == RoomLightMode::Neutral,
        );
        append_separator(room_menu_raw);
        append_checked(
            room_menu_raw,
            CMD_ROOM_SCHEDULE,
            &format!("Evening Schedule ({})", st.room_schedule_label),
            st.room_schedule_enabled,
        );
        append_checked(
            room_menu_raw,
            CMD_ROOM_AUTO_RESET,
            "Auto-Reset at Dawn",
            st.room_auto_reset,
        );
        append_submenu(root.0, room_menu_raw, "Room Lighting");
    }

    append_separator(root.0);

    // Theme submenu
    let theme_menu_raw = unsafe { CreatePopupMenu() };
    if !theme_menu_raw.is_null() {
        append_checked(
            theme_menu_raw,
            CMD_THEME_AUTO,
            "Auto (Weather + Sun)",
            st.theme_mode == ThemeMode::Auto,
        );
        append_checked(
            theme_menu_raw,
            CMD_THEME_LIGHT,
            "Force Light",
            st.theme_mode == ThemeMode::ForceLight,
        );
        append_checked(
            theme_menu_raw,
            CMD_THEME_DARK,
            "Force Dark",
            st.theme_mode == ThemeMode::ForceDark,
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
            matches!(st.blue_mode, BlueLightMode::Active),
        );
        append_checked(
            blue_menu_raw,
            CMD_BLUE_PAUSE_1H,
            "Pause 1h",
            matches!(st.blue_mode, BlueLightMode::PausedUntil(_)),
        );
        append_checked(
            blue_menu_raw,
            CMD_BLUE_PAUSE_DAWN,
            "Pause until Dawn",
            matches!(st.blue_mode, BlueLightMode::PausedUntilDawn),
        );
        append_checked(
            blue_menu_raw,
            CMD_BLUE_DISABLED,
            "Disabled",
            matches!(st.blue_mode, BlueLightMode::Disabled),
        );
        if !st.gdi_extended_range {
            append_separator(blue_menu_raw);
            append_item(
                blue_menu_raw,
                CMD_BLUE_UNLOCK_GDI,
                "Unlock Full Warm Range (<3300K, Admin)...",
            );
        }
        append_submenu(root.0, blue_menu_raw, "Blue Light");
    }

    // DDC/CI Brightness submenu
    let ddc_menu_raw = unsafe { CreatePopupMenu() };
    if !ddc_menu_raw.is_null() {
        append_checked(
            ddc_menu_raw,
            CMD_DDC_AUTO,
            "Auto",
            matches!(st.ddc_mode, DdcMode::Auto),
        );
        append_checked(
            ddc_menu_raw,
            CMD_DDC_PAUSE_1H,
            "Pause 1h",
            matches!(st.ddc_mode, DdcMode::PausedUntil(_)),
        );
        append_checked(
            ddc_menu_raw,
            CMD_DDC_DISABLED,
            "Disabled",
            matches!(st.ddc_mode, DdcMode::Disabled),
        );
        append_separator(ddc_menu_raw);
        append_item(
            ddc_menu_raw,
            CMD_DDC_CALIBRATE_CURRENT,
            "Use Current Brightness as Day Max (100%)",
        );
        append_item(
            ddc_menu_raw,
            CMD_DDC_CALIBRATE_NIGHT_MIN,
            "Use Current Brightness as Night Min (0%)",
        );
        append_separator(ddc_menu_raw);
        append_checked(
            ddc_menu_raw,
            CMD_DDC_SOFTWARE_DIM,
            "Software Dimming for Non-DDC Monitors",
            st.software_dim_unsupported,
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
    append_item(root.0, CMD_OPEN_LOG, "Open lumasync.log");
    append_item(root.0, CMD_RELOAD_CONFIG, "Reload Config");
    append_checked(
        root.0,
        CMD_TOGGLE_AUTOSTART,
        "Start with Windows",
        st.autostart_enabled,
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

/// Displays a native informational message box owned by `hwnd`.
pub fn show_info_message(hwnd: HWND, title: &str, body: &str) {
    let title_w = to_wide_null(title);
    let body_w = to_wide_null(body);
    // SAFETY: Null-terminated UTF-16 caption and text pointers.
    unsafe {
        MessageBoxW(
            hwnd,
            body_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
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

/// Generates an embedded anti-aliased RGBA tray icon at the native `SM_CXSMICON` size
/// (16–64 px) reflecting the active room lighting state:
/// - `Off`: warm sun-gold & twilight-indigo split disc
/// - `Warm`: warm amber lamp glow with golden filament core (chandelier 2700–3000K)
/// - `Neutral`: bright warm-ivory lamp glow with crisp rim (chandelier 3500–4500K)
///
/// Zero external `.ico` file dependencies.
fn create_tray_icon(mode: RoomLightMode) -> HICON {
    // SAFETY: `GetSystemMetrics` has no preconditions.
    let metric = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let size = if metric > 0 {
        metric.clamp(16, 64) as usize
    } else {
        16
    };
    let mut bgra = vec![0u8; size * size * 4];
    // Win32 1-bpp monochrome bitmaps require WORD-aligned (16-bit) scanlines.
    let mask_stride = size.div_ceil(16) * 2;
    let mut mask = vec![0xFFu8; mask_stride * size];

    let center = (size as f64 - 1.0) * 0.5;
    let radius = size as f64 * 0.41;
    let core_r = radius * 0.48;
    let mid_r = radius * 0.82;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f64 - center;
            let dy = y as f64 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > radius + 0.7 {
                continue;
            }
            let edge_alpha = ((radius + 0.7 - dist) / 1.4).clamp(0.0, 1.0);
            let alpha_u8 = (edge_alpha * 255.0).round() as u8;
            if alpha_u8 == 0 {
                continue;
            }
            let (b, g, r) = match mode {
                RoomLightMode::Off => {
                    if (x + y) <= (size - 1) {
                        (45u8, 195u8, 255u8) // Warm amber-gold (sun)
                    } else {
                        (175u8, 95u8, 55u8) // Deep slate-indigo (moon)
                    }
                }
                RoomLightMode::Warm => {
                    if dist <= core_r {
                        (140, 238, 255) // Bright warm-gold filament core
                    } else if dist <= mid_r {
                        (35, 165, 255) // Warm amber glow
                    } else {
                        (20, 105, 200) // Crisp amber-bronze rim
                    }
                }
                RoomLightMode::Neutral => {
                    if dist <= core_r * 1.05 {
                        (245, 252, 255) // Crisp ivory-white core
                    } else if dist <= mid_r {
                        (170, 232, 255) // Soft warm-neutral halo
                    } else {
                        (70, 180, 235) // Soft golden-sky rim
                    }
                }
            };
            let idx = (y * size + x) * 4;
            bgra[idx] = (f64::from(b) * edge_alpha).round() as u8;
            bgra[idx + 1] = (f64::from(g) * edge_alpha).round() as u8;
            bgra[idx + 2] = (f64::from(r) * edge_alpha).round() as u8;
            bgra[idx + 3] = alpha_u8;
            if alpha_u8 > 20 {
                let byte_idx = y * mask_stride + (x / 8);
                mask[byte_idx] &= !(1u8 << (7 - (x % 8)));
            }
        }
    }

    // SAFETY: Valid 32-bpp BGRA pixel buffer and WORD-aligned 1-bpp AND mask.
    let color_bmp = unsafe { CreateBitmap(size as i32, size as i32, 1, 32, bgra.as_ptr().cast()) };
    let mask_bmp = unsafe { CreateBitmap(size as i32, size as i32, 1, 1, mask.as_ptr().cast()) };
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
        let mut decision = EngineDecision {
            theme: Theme::Dark,
            theme_reason: ThemeReason::OvercastDark,
            room_light_mode: RoomLightMode::Off,
            target_kelvin: 5800,
            should_apply_kelvin: false,
            global_brightness_pct: 45,
            brightness_factor: 0.43,
            ddc_active: true,
            blue_light_paused: false,
            estimated_lux: 2400.0,
            solar_elevation_deg: 22.0,
            base_kelvin: 5800,
            base_brightness_factor: 0.43,
            user_blue_paused: false,
            ddc_user_active: true,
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

        let tip = format_tray_tooltip(&decision, &ddc, None, None);
        assert_eq!(
            tip,
            "LumaSync: Dark (Overcast, ~2400 lx) | 5800K | DDC: 2/2 (45%)"
        );
        assert!(tip.encode_utf16().count() <= 127);

        decision.room_light_mode = RoomLightMode::Warm;
        decision.target_kelvin = 2700;
        let tip_room = format_tray_tooltip(&decision, &ddc, Some(3300), None);
        assert!(tip_room.contains("[Warm Room]"));
        assert!(tip_room.contains("2700K(cap 3300K)"));
        assert!(tip_room.encode_utf16().count() <= 127);

        // Partial per-monitor pause keeps active Kelvin & DDC telemetry visible.
        decision.blue_light_paused = true;
        decision.ddc_active = false;
        let tip_partial = format_tray_tooltip(&decision, &ddc, Some(3300), Some((2700, 1, true)));
        assert!(tip_partial.contains("2700K(cap 3300K) [1 paused]"));
        assert!(tip_partial.contains("DDC: 2/2 (45%)"));
        assert!(!tip_partial.contains("DDC: Paused"));
        assert!(tip_partial.encode_utf16().count() <= 127);
    }
}
