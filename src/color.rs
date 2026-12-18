//! OS-independent calibrated Planckian / Tanner Helland Kelvin-to-RGB conversion
//! shared by Windows (GDI LUT), macOS (CoreGraphics), and Linux (X11/Wayland).

/// Lowest Planckian color temperature whose normalized Tanner Helland RGB multipliers
/// stay at or above `0.51` on every channel (required by stock Windows `SetDeviceGammaRamp`
/// without `GdiICMGammaRange = 256`).
pub const GDI_SAFE_MIN_KELVIN: u32 = 3300;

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

/// Returns a GDI-safe `(effective_kelvin, (r, g, b))` pair strictly on the Planckian locus,
/// avoiding the pink/magenta cast caused by clamping only the blue channel to `0.51`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn gdi_safe_kelvin_rgb(kelvin: u32) -> (u32, (f64, f64, f64)) {
    let eff = kelvin.clamp(GDI_SAFE_MIN_KELVIN, 6500);
    (eff, kelvin_to_rgb(eff))
}

/// Estimated relative photopic luminance transmittance (`0.0..=1.0`) for an sRGB (`gamma = 2.2`)
/// display after applying the Kelvin LUT multipliers.
#[cfg(test)]
pub fn estimated_photopic_transmittance(kelvin: u32) -> f64 {
    let (r, g, b) = kelvin_to_rgb(kelvin);
    0.2126 * r.powf(2.2) + 0.7152 * g.powf(2.2) + 0.0722 * b.powf(2.2)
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
    fn gdi_safe_fallback_stays_on_planckian_locus_without_magenta() {
        let (k_low, (r, g, b)) = gdi_safe_kelvin_rgb(2100);
        assert_eq!(k_low, GDI_SAFE_MIN_KELVIN);
        assert_eq!(r, 1.0);
        assert!(b >= 0.51, "blue channel {b} below GDI limit");
        assert!(
            g - b > 0.15,
            "expected warm white without magenta: g={g}, b={b}"
        );

        let (k_mid, rgb_mid) = gdi_safe_kelvin_rgb(4800);
        assert_eq!(k_mid, 4800);
        assert_eq!(rgb_mid, kelvin_to_rgb(4800));
    }

    #[test]
    fn photopic_transmittance_decreases_monotonically_with_warming() {
        assert!((estimated_photopic_transmittance(6500) - 1.0).abs() < 1e-6);
        let t_2100 = estimated_photopic_transmittance(2100);
        assert!((0.38..=0.45).contains(&t_2100), "got {t_2100}");
        let mut prev = 1.01;
        for k in (1800..=6500).rev().step_by(200) {
            let t = estimated_photopic_transmittance(k);
            assert!(t <= prev + 1e-6, "non-monotonic transmittance at {k}K");
            prev = t;
        }
    }
}
