//! Per-monitor 16-bit Gamma LUT blue-light filter, HDR bypass, smooth ramp,
//! and guaranteed original-LUT restoration on exit, session end, or panic.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
use windows_sys::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};

use super::display_topology::DisplayInfo;
use super::{last_os_error, to_wide_null};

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

/// Process-wide store of original calibration LUTs keyed by `gdi_device_name` (`\\.\DISPLAYx`),
/// used for guaranteed restoration on normal exit, `WM_ENDSESSION`, and `std::panic::set_hook`.
static ORIGINAL_RAMPS: OnceLock<Mutex<HashMap<String, GammaRamp>>> = OnceLock::new();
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
/// Compares the live ramp against the last ramp we applied and re-applies it if it differs.
/// Returns the number of displays that had to be re-applied.
pub fn reapply_if_drifted(displays: &[DisplayInfo]) -> usize {
    let mut fixed = 0;
    for d in displays {
        if d.is_hdr {
            continue;
        }
        let expected = expected_ramps()
            .lock()
            .ok()
            .and_then(|g| g.get(&d.gdi_device_name).cloned());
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

fn original_ramps() -> &'static Mutex<HashMap<String, GammaRamp>> {
    ORIGINAL_RAMPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gamma_warned() -> &'static Mutex<HashSet<String>> {
    GAMMA_WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Clamps RGB multipliers to `>= 0.51` so stock Windows GDI (`SetDeviceGammaRamp`
/// without `GdiIcmGammaRangeSet=256`) accepts the LUT without rejecting it.
pub fn clamp_gdi_safe_rgb(mult: (f64, f64, f64)) -> (f64, f64, f64) {
    (
        mult.0.clamp(0.51, 1.0),
        mult.1.clamp(0.51, 1.0),
        mult.2.clamp(0.51, 1.0),
    )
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

/// Captures the original calibration LUT for `gdi_device_name` ONLY if not yet stored.
/// Never overwrites an existing captured original LUT on topology refresh or wake.
pub fn capture_original_if_new(gdi_device_name: &str) {
    let Ok(guard) = original_ramps().lock() else {
        return;
    };
    if guard.contains_key(gdi_device_name) {
        return;
    }
    drop(guard);

    let Some(dc) = create_display_dc(gdi_device_name) else {
        log::warn!(
            "CreateDCW failed for {} while capturing LUT (err {})",
            gdi_device_name,
            last_os_error()
        );
        return;
    };

    let mut ramp = GammaRamp::default();
    // SAFETY: `dc.0` is a valid display DC and `ramp` has `[u16; 256] * 3` layout.
    let ok = unsafe { GetDeviceGammaRamp(dc.0, (&mut ramp as *mut GammaRamp).cast::<c_void>()) };
    if ok == 0 {
        log::warn!(
            "GetDeviceGammaRamp failed for {} (err {}); using linear baseline",
            gdi_device_name,
            last_os_error()
        );
        ramp = GammaRamp::default();
    } else if looks_tinted(&ramp) {
        log::warn!(
            "Captured LUT for {gdi_device_name} looks tinted (leftover filter?); using linear baseline"
        );
        ramp = GammaRamp::default();
    }

    if let Ok(mut guard) = original_ramps().lock() {
        guard.entry(gdi_device_name.to_string()).or_insert(ramp);
    }
}

/// Applies `kelvin` across all active displays, bypassing any HDR-enabled display.
pub fn apply_kelvin_to_displays(displays: &[DisplayInfo], kelvin: u32) {
    let mult = kelvin_to_rgb(kelvin);
    for d in displays {
        if d.is_hdr {
            log::debug!(
                "Skipping SetDeviceGammaRamp for HDR display {}",
                d.friendly_name
            );
            continue;
        }
        capture_original_if_new(&d.gdi_device_name);

        let base = original_ramps()
            .lock()
            .ok()
            .and_then(|g| g.get(&d.gdi_device_name).cloned())
            .unwrap_or_default();

        let Some(dc) = create_display_dc(&d.gdi_device_name) else {
            log::warn!(
                "CreateDCW failed applying gamma to {} (err {})",
                d.gdi_device_name,
                last_os_error()
            );
            continue;
        };

        let target = multiply_ramp(&base, mult);
        // SAFETY: `dc.0` is a valid display DC and `target` is `#[repr(C)]` `WORD[3][256]`.
        let mut ok =
            unsafe { SetDeviceGammaRamp(dc.0, (&target as *const GammaRamp).cast::<c_void>()) };
        let mut applied = target;

        if ok == 0 {
            // Stock Windows GDI rejects ramps with channel multipliers < 0.50 unless
            // `GdiIcmGammaRangeSet=256` is configured; retry with GDI-safe 0.51 floor.
            let safe_mult = clamp_gdi_safe_rgb(mult);
            if safe_mult != mult {
                let safe_target = multiply_ramp(&base, safe_mult);
                // SAFETY: Valid DC and `GammaRamp` layout.
                ok = unsafe {
                    SetDeviceGammaRamp(dc.0, (&safe_target as *const GammaRamp).cast::<c_void>())
                };
                applied = safe_target;
            }
            if ok == 0 {
                let linear_safe = multiply_ramp(&GammaRamp::default(), safe_mult);
                // SAFETY: Valid DC and `GammaRamp` layout.
                ok = unsafe {
                    SetDeviceGammaRamp(dc.0, (&linear_safe as *const GammaRamp).cast::<c_void>())
                };
                applied = linear_safe;
            }
        }

        if ok != 0 {
            if let Ok(mut exp) = expected_ramps().lock() {
                exp.insert(d.gdi_device_name.clone(), applied);
            }
            if let Ok(mut warned) = gamma_warned().lock() {
                warned.remove(&d.gdi_device_name);
            }
        } else {
            let should_warn = gamma_warned()
                .lock()
                .map(|mut w| w.insert(d.gdi_device_name.clone()))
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
}

/// Restores all captured original monitor LUTs. Safe to call from exit, `WM_ENDSESSION`,
/// and `std::panic::set_hook`.
pub fn restore_all_original_ramps() {
    let snapshot: Vec<(String, GammaRamp)> = match original_ramps().lock() {
        Ok(guard) => guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        Err(poisoned) => poisoned
            .into_inner()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };

    for (dev_name, orig) in snapshot {
        if let Some(dc) = create_display_dc(&dev_name) {
            // SAFETY: `dc.0` is valid and `orig` matches `SetDeviceGammaRamp` layout.
            unsafe {
                SetDeviceGammaRamp(dc.0, (&orig as *const GammaRamp).cast::<c_void>());
            }
        }
    }
}

/// Calibrated Planckian / Tanner Helland RGB multipliers (`[0.0..=1.0]`) for `1800K..=6500K`,
/// normalized so `6500K` produces exact `(1.0, 1.0, 1.0)`.
pub fn kelvin_to_rgb(kelvin: u32) -> (f64, f64, f64) {
    let k = f64::from(kelvin.clamp(1800, 6500));
    if (k - 6500.0).abs() < 0.5 {
        return (1.0, 1.0, 1.0);
    }

    let (r_raw, g_raw, b_raw) = raw_helland_rgb(k);
    let (r_65, g_65, b_65) = raw_helland_rgb(6500.0);

    // Normalize relative to 6500K white point so 6500K is exact identity.
    let r = (r_raw / r_65).clamp(0.0, 1.0);
    let g = (g_raw / g_65).clamp(0.0, 1.0);
    let b = (b_raw / b_65).clamp(0.0, 1.0);
    (r, g, b)
}

fn raw_helland_rgb(kelvin: f64) -> (f64, f64, f64) {
    let temp = kelvin / 100.0;
    let r = if temp <= 66.0 {
        255.0
    } else {
        (329.698727446 * (temp - 60.0).powf(-0.1332047592)).clamp(0.0, 255.0)
    };
    let g = if temp <= 66.0 {
        (99.4708025861 * temp.ln() - 161.1195681661).clamp(0.0, 255.0)
    } else {
        (288.1221695283 * (temp - 60.0).powf(-0.0755148492)).clamp(0.0, 255.0)
    };
    let b = if temp >= 66.0 {
        255.0
    } else if temp <= 19.0 {
        // Soft floor below 1900K rather than hard 0 to avoid posterizing blue channel.
        ((temp - 10.0).max(1.0) / 9.0) * 18.0
    } else {
        (138.5177312231 * (temp - 10.0).ln() - 305.0447927307).clamp(0.0, 255.0)
    };
    (r / 255.0, g / 255.0, b / 255.0)
}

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
    fn gdi_safe_clamp_enforces_half_scale_floor() {
        assert_eq!(clamp_gdi_safe_rgb((1.0, 0.72, 0.28)), (1.0, 0.72, 0.51));
        assert_eq!(clamp_gdi_safe_rgb((1.0, 0.90, 0.80)), (1.0, 0.90, 0.80));
    }
}
