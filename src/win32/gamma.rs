//! Per-monitor 16-bit Gamma LUT blue-light filter, HDR bypass, smooth ramp,
//! and guaranteed original-LUT restoration on exit, session end, or panic.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_BINARY, REG_DWORD, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};
use windows_sys::Win32::UI::Shell::ShellExecuteW;

use super::display_topology::DisplayInfo;
use super::{last_os_error, to_wide_null};
use crate::color::gdi_safe_kelvin_rgb;
pub use crate::color::kelvin_to_rgb;

const ICM_KEY: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ICM";
const NIGHT_LIGHT_STATE_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CloudStore\\Store\\DefaultAccount\\Current\\default$windows.data.bluelightreduction.bluelightreductionstate\\windows.data.bluelightreduction.bluelightreductionstate";

/// Outcome summary of applying a Kelvin target across SDR displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GammaApplyReport {
    pub applied_kelvin: u32,
    pub gdi_clamped: bool,
}

impl Default for GammaApplyReport {
    fn default() -> Self {
        Self {
            applied_kelvin: 6500,
            gdi_clamped: false,
        }
    }
}

/// Windows 256-entry 16-bit RGB gamma ramp layout (`WORD[3][256]`).
#[repr(C)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GammaRamp {
    pub red: [u16; 256],
    pub green: [u16; 256],
    pub blue: [u16; 256],
}

impl Default for GammaRamp {
    fn default() -> Self {
        let mut ramp = Self {
            red: [0; 256],
            green: [0; 256],
            blue: [0; 256],
        };
        for i in 0..256 {
            let v = (i * 257) as u16;
            ramp.red[i] = v;
            ramp.green[i] = v;
            ramp.blue[i] = v;
        }
        ramp
    }
}

/// Stored baseline calibration LUT paired with the display's latest GDI device name
/// (updated if Windows swaps `\\.\DISPLAYx` indices after sleep/wake).
#[derive(Debug, Clone)]
struct StoredOriginalRamp {
    gdi_device_name: String,
    ramp: GammaRamp,
}

/// Process-wide store of original calibration LUTs keyed by `display.stable_id`,
/// used for guaranteed restoration on normal exit, `WM_ENDSESSION`, and `std::panic::set_hook`.
static ORIGINAL_RAMPS: OnceLock<Mutex<HashMap<String, StoredOriginalRamp>>> = OnceLock::new();
static GAMMA_WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static EXPECTED_RAMPS: OnceLock<Mutex<HashMap<String, GammaRamp>>> = OnceLock::new();

fn expected_ramps() -> &'static Mutex<HashMap<String, GammaRamp>> {
    EXPECTED_RAMPS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns true if a captured "original" ramp is visibly tinted (e.g. captured while a
/// previous filter was still active after a crash/kill) and must not be used as baseline.
pub fn looks_tinted(ramp: &GammaRamp) -> bool {
    let r = f64::from(ramp.red[255]);
    let g = f64::from(ramp.green[255]);
    let b = f64::from(ramp.blue[255]);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    max <= 0.0 || min / max < 0.93
}

fn ramps_close(a: &GammaRamp, b: &GammaRamp) -> bool {
    (0..256).step_by(15).chain(std::iter::once(255)).all(|i| {
        a.red[i].abs_diff(b.red[i]) <= 768
            && a.green[i].abs_diff(b.green[i]) <= 768
            && a.blue[i].abs_diff(b.blue[i]) <= 768
    })
}

/// Cheap drift check: games and the lock screen often overwrite the gamma ramp after we set it.
/// Compares the live ramp against the last ramp we applied (keyed by `stable_id`) and re-applies
/// it if it differs. Returns the number of displays that had to be re-applied.
pub fn reapply_if_drifted(displays: &[DisplayInfo]) -> usize {
    let mut fixed = 0;
    for d in displays {
        if d.is_hdr {
            continue;
        }
        let expected = expected_ramps()
            .lock()
            .ok()
            .and_then(|g| g.get(&d.stable_id).cloned());
        let Some(expected) = expected else {
            continue;
        };
        let Some(dc) = create_display_dc(&d.gdi_device_name) else {
            continue;
        };
        let mut live = GammaRamp::default();
        // SAFETY: valid DC and `GammaRamp` layout.
        let got =
            unsafe { GetDeviceGammaRamp(dc.0, (&mut live as *mut GammaRamp).cast::<c_void>()) };
        if got != 0 && ramps_close(&live, &expected) {
            continue;
        }
        // SAFETY: valid DC and `GammaRamp` layout.
        let ok =
            unsafe { SetDeviceGammaRamp(dc.0, (&expected as *const GammaRamp).cast::<c_void>()) };
        if ok != 0 {
            log::info!("Gamma drift detected on {}; re-applied", d.friendly_name);
            fixed += 1;
        }
    }
    fixed
}

fn original_ramps() -> &'static Mutex<HashMap<String, StoredOriginalRamp>> {
    ORIGINAL_RAMPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gamma_warned() -> &'static Mutex<HashSet<String>> {
    GAMMA_WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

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

/// Checks read-only whether Windows `GdiICMGammaRange` is unlocked (`>= 256`),
/// allowing `SetDeviceGammaRamp` to apply temperatures below `3300K` (e.g. `2100K-2700K`).
pub fn is_extended_gamma_range_enabled() -> bool {
    let key_w = to_wide_null(ICM_KEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: Null-terminated HKLM registry path opened strictly read-only.
    let status =
        unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status != ERROR_SUCCESS || hkey.is_null() {
        return false;
    }
    let guard = RegGuard(hkey);

    let val_w = to_wide_null("GdiICMGammaRange");
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let mut reg_type: u32 = 0;
    // SAFETY: `data` buffer matches `size` for reading a `REG_DWORD`.
    let q = unsafe {
        RegQueryValueExW(
            guard.0,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            (&mut data as *mut u32).cast::<u8>(),
            &mut size,
        )
    };
    q == ERROR_SUCCESS && reg_type == REG_DWORD && size == 4 && data >= 256
}

/// Launches an elevated UAC prompt to set `HKLM\...\ICM\GdiICMGammaRange = 256` (DWORD).
/// Requires signing out and back in (or rebooting) for Windows GDI to honor the new range.
pub fn launch_unlock_gdi_gamma_uac() -> bool {
    let verb = to_wide_null("runas");
    let file = to_wide_null("reg.exe");
    let params = to_wide_null(
        "add \"HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ICM\" /v GdiICMGammaRange /t REG_DWORD /d 256 /f",
    );
    // SAFETY: Null-terminated ShellExecuteW strings requesting user-confirmed UAC elevation.
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    (res as isize) > 32
}

/// Best-effort parser for Windows 10/11 `bluelightreductionstate` CloudStore `Data` blob.
/// Locates the last `[0x43, 0x42, 0x01, 0x00]` header marker and checks for the active `[0x10, 0x00]` tag.
pub fn parse_windows_night_light_active(data: &[u8]) -> bool {
    const MARKER: [u8; 4] = [0x43, 0x42, 0x01, 0x00];
    let Some(pos) = data.windows(MARKER.len()).rposition(|w| w == MARKER) else {
        return false;
    };
    data.get(pos + MARKER.len()..)
        .is_some_and(|rest| rest.starts_with(&[0x10, 0x00]))
}

/// Checks read-only whether Windows built-in Night Light appears to be active (potential double-warm conflict).
pub fn is_windows_night_light_active() -> bool {
    let key_w = to_wide_null(NIGHT_LIGHT_STATE_KEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: Null-terminated HKCU registry path opened strictly read-only.
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status != ERROR_SUCCESS || hkey.is_null() {
        return false;
    }
    let guard = RegGuard(hkey);

    let val_w = to_wide_null("Data");
    let mut buf = [0u8; 256];
    let mut size: u32 = buf.len() as u32;
    let mut reg_type: u32 = 0;
    // SAFETY: `buf` matches `size` for reading a `REG_BINARY` payload.
    let q = unsafe {
        RegQueryValueExW(
            guard.0,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if q != ERROR_SUCCESS || reg_type != REG_BINARY || size == 0 {
        return false;
    }
    parse_windows_night_light_active(&buf[..(size as usize).min(buf.len())])
}

/// Opens the Windows Night Light settings page (`ms-settings:nightlight`).
pub fn open_windows_night_light_settings() {
    let verb = to_wide_null("open");
    let target = to_wide_null("ms-settings:nightlight");
    // SAFETY: Null-terminated verb and Settings URI.
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
    }
}

/// Computes a safe LUT software dimming scalar (`0.45..=1.0`).
/// When `!gdi_extended_range`, keeps every RGB channel above stock Windows GDI's `0.515` floor
/// so `SetDeviceGammaRamp` never rejects the ramp.
pub fn compute_software_dim_scale(
    dim_scale: f64,
    rgb: (f64, f64, f64),
    gdi_extended_range: bool,
) -> f64 {
    let clamped = if dim_scale.is_finite() {
        dim_scale.clamp(0.45, 1.0)
    } else {
        1.0
    };
    if gdi_extended_range {
        clamped
    } else {
        let min_ch = rgb.0.min(rgb.1).min(rgb.2).max(0.01);
        let min_allowed = (0.515 / min_ch).clamp(0.515, 1.0);
        clamped.max(min_allowed)
    }
}

struct DcGuard(HDC);

impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created by `CreateDCW` and is released once on Drop.
            unsafe {
                DeleteDC(self.0);
            }
        }
    }
}

fn create_display_dc(gdi_device_name: &str) -> Option<DcGuard> {
    let driver = to_wide_null("DISPLAY");
    let dev = to_wide_null(gdi_device_name);
    // SAFETY: Null-terminated driver/device names; returns null on failure.
    let hdc = unsafe {
        CreateDCW(
            driver.as_ptr(),
            dev.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if hdc.is_null() {
        None
    } else {
        Some(DcGuard(hdc))
    }
}

/// Captures the original calibration LUT for `display.stable_id` ONLY if not yet stored.
/// Never overwrites an existing captured original LUT on topology refresh or wake; only updates
/// its latest `gdi_device_name` mapping if Windows reassigned `\\.\DISPLAYx` indices.
pub fn capture_original_if_new(display: &DisplayInfo) {
    if let Ok(mut guard) = original_ramps().lock()
        && let Some(existing) = guard.get_mut(&display.stable_id)
    {
        if existing.gdi_device_name != display.gdi_device_name {
            existing.gdi_device_name = display.gdi_device_name.clone();
        }
        return;
    }

    let Some(dc) = create_display_dc(&display.gdi_device_name) else {
        log::warn!(
            "CreateDCW failed for {} ({}) while capturing LUT (err {})",
            display.friendly_name,
            display.gdi_device_name,
            last_os_error()
        );
        return;
    };

    let mut ramp = GammaRamp::default();
    // SAFETY: `dc.0` is a valid display DC and `ramp` has `[u16; 256] * 3` layout.
    let ok = unsafe { GetDeviceGammaRamp(dc.0, (&mut ramp as *mut GammaRamp).cast::<c_void>()) };
    if ok == 0 {
        log::warn!(
            "GetDeviceGammaRamp failed for {} ({}, err {}); using linear baseline",
            display.friendly_name,
            display.gdi_device_name,
            last_os_error()
        );
        ramp = GammaRamp::default();
    } else if looks_tinted(&ramp) {
        log::warn!(
            "Captured LUT for {} ({}) looks tinted (leftover filter?); using linear baseline",
            display.friendly_name,
            display.gdi_device_name
        );
        ramp = GammaRamp::default();
    }

    if let Ok(mut guard) = original_ramps().lock() {
        guard
            .entry(display.stable_id.clone())
            .or_insert_with(|| StoredOriginalRamp {
                gdi_device_name: display.gdi_device_name.clone(),
                ramp,
            });
    }
}

/// Applies per-display Kelvin targets across all active SDR displays, bypassing HDR displays.
/// When `gdi_extended_range` is `false` and `requested_k < GDI_SAFE_MIN_KELVIN`, directly applies
/// the Planckian `3300K` fallback in a single `SetDeviceGammaRamp` call (avoiding rejected kernel calls).
pub fn apply_per_display_kelvin(
    displays: &[DisplayInfo],
    targets_by_id: &HashMap<String, u32>,
    dim_scales_by_id: &HashMap<String, f64>,
    default_kelvin: u32,
    gdi_extended_range: bool,
) -> GammaApplyReport {
    let mut report = GammaApplyReport {
        applied_kelvin: default_kelvin,
        gdi_clamped: false,
    };

    for d in displays {
        if d.is_hdr {
            log::debug!(
                "Skipping SetDeviceGammaRamp for HDR display {}",
                d.friendly_name
            );
            continue;
        }
        capture_original_if_new(d);

        let base = original_ramps()
            .lock()
            .ok()
            .and_then(|g| g.get(&d.stable_id).map(|e| e.ramp.clone()))
            .unwrap_or_default();

        let Some(dc) = create_display_dc(&d.gdi_device_name) else {
            log::warn!(
                "CreateDCW failed applying gamma to {} ({}, err {})",
                d.friendly_name,
                d.gdi_device_name,
                last_os_error()
            );
            continue;
        };

        let kelvin = targets_by_id
            .get(&d.stable_id)
            .copied()
            .unwrap_or(default_kelvin);
        let dim_scale = dim_scales_by_id.get(&d.stable_id).copied().unwrap_or(1.0);

        let (initial_k, initial_rgb, pre_clamped) =
            if !gdi_extended_range && kelvin < crate::color::GDI_SAFE_MIN_KELVIN {
                let (safe_k, safe_mult) = gdi_safe_kelvin_rgb(kelvin);
                (safe_k, safe_mult, true)
            } else {
                (kelvin, kelvin_to_rgb(kelvin), false)
            };
        let eff_dim = compute_software_dim_scale(dim_scale, initial_rgb, gdi_extended_range);
        let initial_mult = (
            initial_rgb.0 * eff_dim,
            initial_rgb.1 * eff_dim,
            initial_rgb.2 * eff_dim,
        );

        let target = multiply_ramp(&base, initial_mult);
        // SAFETY: `dc.0` is a valid display DC and `target` is `#[repr(C)]` `WORD[3][256]`.
        let mut ok =
            unsafe { SetDeviceGammaRamp(dc.0, (&target as *const GammaRamp).cast::<c_void>()) };
        let mut applied = target;
        let mut used_fallback = pre_clamped;
        let mut safe_k = initial_k;

        if ok == 0 {
            // If dimming or stock GDI range caused rejection, retry undimmed strictly along the
            // Planckian locus so Kelvin protection always succeeds.
            let (planck_k, safe_mult) = gdi_safe_kelvin_rgb(kelvin);
            safe_k = planck_k;
            let safe_target = multiply_ramp(&base, safe_mult);
            // SAFETY: Valid DC and `GammaRamp` layout.
            ok = unsafe {
                SetDeviceGammaRamp(dc.0, (&safe_target as *const GammaRamp).cast::<c_void>())
            };
            applied = safe_target;
            if ok != 0 && planck_k != kelvin {
                used_fallback = true;
            }
            if ok == 0 {
                let linear_safe = multiply_ramp(&GammaRamp::default(), safe_mult);
                // SAFETY: Valid DC and `GammaRamp` layout.
                ok = unsafe {
                    SetDeviceGammaRamp(dc.0, (&linear_safe as *const GammaRamp).cast::<c_void>())
                };
                applied = linear_safe;
                if ok != 0 && planck_k != kelvin {
                    used_fallback = true;
                }
            }
        }

        if ok != 0 {
            if used_fallback {
                report.gdi_clamped = true;
                report.applied_kelvin = report.applied_kelvin.max(safe_k);
            }
            if let Ok(mut exp) = expected_ramps().lock() {
                exp.insert(d.stable_id.clone(), applied);
            }
            if let Ok(mut warned) = gamma_warned().lock() {
                warned.remove(&d.stable_id);
            }
        } else {
            let should_warn = gamma_warned()
                .lock()
                .map(|mut w| w.insert(d.stable_id.clone()))
                .unwrap_or(false);
            if should_warn {
                log::warn!(
                    "SetDeviceGammaRamp failed for {} at {}K (err {})",
                    d.friendly_name,
                    kelvin,
                    last_os_error()
                );
            }
        }
    }

    report
}

/// Restores the captured original LUT for a single display (used when a monitor switches SDR -> HDR)
/// and clears its expected drift-check ramp so LumaSync stops touching it while HDR is active.
pub fn restore_original_for_display(display: &DisplayInfo) {
    if let Ok(mut exp) = expected_ramps().lock() {
        exp.remove(&display.stable_id);
    }
    let orig = original_ramps()
        .lock()
        .ok()
        .and_then(|g| g.get(&display.stable_id).map(|e| e.ramp.clone()));
    if let Some(orig) = orig
        && let Some(dc) = create_display_dc(&display.gdi_device_name)
    {
        // SAFETY: `dc.0` is valid and `orig` matches `SetDeviceGammaRamp` layout.
        unsafe {
            SetDeviceGammaRamp(dc.0, (&orig as *const GammaRamp).cast::<c_void>());
        }
        log::info!(
            "Restored original LUT for {} ({}) before HDR bypass",
            display.friendly_name,
            display.gdi_device_name
        );
    }
}

/// Restores all captured original monitor LUTs. Safe to call from exit, `WM_ENDSESSION`,
/// and `std::panic::set_hook`.
pub fn restore_all_original_ramps() {
    let snapshot: Vec<StoredOriginalRamp> = match original_ramps().lock() {
        Ok(guard) => guard.values().cloned().collect(),
        Err(poisoned) => poisoned.into_inner().values().cloned().collect(),
    };

    for entry in snapshot {
        if let Some(dc) = create_display_dc(&entry.gdi_device_name) {
            // SAFETY: `dc.0` is valid and `entry.ramp` matches `SetDeviceGammaRamp` layout.
            unsafe {
                SetDeviceGammaRamp(dc.0, (&entry.ramp as *const GammaRamp).cast::<c_void>());
            }
        }
    }
}

// `kelvin_to_rgb` is re-exported from `crate::color`.

/// Multiplies each channel of the monitor's captured original LUT by `(r, g, b)` multipliers.
pub fn multiply_ramp(orig: &GammaRamp, mult: (f64, f64, f64)) -> GammaRamp {
    let mut out = GammaRamp::default();
    let mr = mult.0.clamp(0.0, 1.0);
    let mg = mult.1.clamp(0.0, 1.0);
    let mb = mult.2.clamp(0.0, 1.0);

    for i in 0..256 {
        out.red[i] = (f64::from(orig.red[i]) * mr).round().clamp(0.0, 65535.0) as u16;
        out.green[i] = (f64::from(orig.green[i]) * mg).round().clamp(0.0, 65535.0) as u16;
        out.blue[i] = (f64::from(orig.blue[i]) * mb).round().clamp(0.0, 65535.0) as u16;
    }
    out
}

/// Smooth Kelvin transition tracker driven by `TIMER_GAMMA_RAMP` (only active during ramps).
#[derive(Debug, Clone)]
pub struct RampState {
    pub current_kelvin: u32,
    start_kelvin: u32,
    pub target_kelvin: u32,
    elapsed_ms: u32,
    duration_ms: u32,
    pub active: bool,
}

impl Default for RampState {
    fn default() -> Self {
        Self {
            current_kelvin: 6500,
            start_kelvin: 6500,
            target_kelvin: 6500,
            elapsed_ms: 0,
            duration_ms: 3000,
            active: false,
        }
    }
}

impl RampState {
    pub fn start(&mut self, target_kelvin: u32, duration_ms: u32) {
        if self.current_kelvin == target_kelvin {
            self.target_kelvin = target_kelvin;
            self.active = false;
            return;
        }
        self.start_kelvin = self.current_kelvin;
        self.target_kelvin = target_kelvin;
        self.elapsed_ms = 0;
        self.duration_ms = duration_ms.max(1);
        self.active = true;
    }

    /// Advances the ramp by `step_ms` and returns `(new_kelvin, finished)`.
    pub fn step(&mut self, step_ms: u32) -> (u32, bool) {
        if !self.active {
            return (self.current_kelvin, true);
        }
        self.elapsed_ms = self.elapsed_ms.saturating_add(step_ms);
        let t = (f64::from(self.elapsed_ms) / f64::from(self.duration_ms)).clamp(0.0, 1.0);
        let smooth = 0.5 * (1.0 - (std::f64::consts::PI * t).cos());
        let k = (f64::from(self.start_kelvin)
            + (f64::from(self.target_kelvin) - f64::from(self.start_kelvin)) * smooth)
            .round() as u32;
        self.current_kelvin = k;
        if t >= 1.0 {
            self.current_kelvin = self.target_kelvin;
            self.active = false;
            (self.current_kelvin, true)
        } else {
            (self.current_kelvin, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kelvin_6500_is_exact_identity_and_warmer_reduces_blue_monotonically() {
        assert_eq!(kelvin_to_rgb(6500), (1.0, 1.0, 1.0));
        let mut prev_b = 1.1;
        for k in (1800..=6500).rev().step_by(300) {
            let (r, g, b) = kelvin_to_rgb(k);
            assert!(r >= g && g >= b, "unexpected channel order at {k}K");
            assert!(b <= prev_b + 1e-6, "blue not monotonic at {k}K");
            prev_b = b;
        }
    }

    #[test]
    fn multiply_ramp_scales_and_clamps_against_original_lut() {
        let orig = GammaRamp::default();
        let identity = multiply_ramp(&orig, (1.0, 1.0, 1.0));
        assert_eq!(identity, orig);

        let half_blue = multiply_ramp(&orig, (1.0, 0.8, 0.5));
        assert_eq!(half_blue.red[255], 65535);
        assert_eq!(half_blue.green[255], (65535.0_f64 * 0.8).round() as u16);
        assert_eq!(half_blue.blue[255], (65535.0_f64 * 0.5).round() as u16);
    }

    #[test]
    fn ramp_state_interpolates_smoothly_to_target() {
        let mut ramp = RampState::default();
        ramp.start(3500, 3000);
        assert!(ramp.active);
        let (mid, done) = ramp.step(1500);
        assert!(!done);
        assert_eq!(mid, 5000);
        let (end, done2) = ramp.step(1500);
        assert!(done2);
        assert_eq!(end, 3500);
        assert!(!ramp.active);
    }

    #[test]
    fn tinted_original_ramp_is_detected_and_drift_compare_tolerates_quantization() {
        let clean = GammaRamp::default();
        assert!(!looks_tinted(&clean));
        let tinted = multiply_ramp(&clean, (1.0, 0.70, 0.50));
        assert!(looks_tinted(&tinted));

        let mut quantized = clean.clone();
        for v in quantized.red.iter_mut() {
            *v &= 0xFF00;
        }
        assert!(ramps_close(&clean, &quantized));
        assert!(!ramps_close(&clean, &tinted));
    }

    #[test]
    fn gdi_safe_fallback_preserves_planckian_warm_white() {
        let (eff_k, (r, g, b)) = gdi_safe_kelvin_rgb(2100);
        assert_eq!(eff_k, 3300);
        assert_eq!(r, 1.0);
        assert!(g > b + 0.15, "magenta shift detected: g={g}, b={b}");
        assert!(b >= 0.51);
        assert_eq!(gdi_safe_kelvin_rgb(4800).0, 4800);
    }

    #[test]
    fn parse_windows_night_light_active_handles_win10_and_win11_blobs() {
        let on_blob = [
            0x43, 0x42, 0x01, 0x00, 0x10, 0x00, 0xD0, 0x0A, 0x02, 0xC6, 0x14,
        ];
        let off_blob = [0x43, 0x42, 0x01, 0x00, 0xD0, 0x0A, 0x02, 0xC6, 0x14];
        let nested_on = [
            0x02, 0x00, 0x43, 0x42, 0x01, 0x00, 0x00, 0x43, 0x42, 0x01, 0x00, 0x10, 0x00, 0xD0,
        ];
        let nested_off = [
            0x02, 0x00, 0x43, 0x42, 0x01, 0x00, 0x10, 0x00, 0x43, 0x42, 0x01, 0x00, 0xD0, 0x0A,
        ];
        assert!(parse_windows_night_light_active(&on_blob));
        assert!(!parse_windows_night_light_active(&off_blob));
        assert!(parse_windows_night_light_active(&nested_on));
        assert!(!parse_windows_night_light_active(&nested_off));
        assert!(!parse_windows_night_light_active(&[]));
        assert!(!parse_windows_night_light_active(&[0x43, 0x42, 0x01, 0x00]));
    }

    #[test]
    fn gdi_safe_software_dim_respects_channel_floor() {
        let rgb_3300 = kelvin_to_rgb(3300);
        // Stock GDI refuses channels < ~0.51; software dim must stay >= 0.515 on blue.
        let safe_scale = compute_software_dim_scale(0.60, rgb_3300, false);
        assert!(
            rgb_3300.2 * safe_scale >= 0.514,
            "blue channel {} below GDI floor",
            rgb_3300.2 * safe_scale
        );
        // Unlocked GdiICMGammaRange allows full 0.60 dimming.
        assert!((compute_software_dim_scale(0.60, rgb_3300, true) - 0.60).abs() < 1e-6);
        // Clamps extreme values cleanly.
        assert!((compute_software_dim_scale(0.10, (1.0, 1.0, 1.0), true) - 0.45).abs() < 1e-6);
        assert!((compute_software_dim_scale(f64::NAN, (1.0, 1.0, 1.0), true) - 1.0).abs() < 1e-6);
    }
}
