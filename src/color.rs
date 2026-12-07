//! OS-independent calibrated Planckian / Tanner Helland Kelvin-to-RGB conversion
//! shared by Windows (GDI LUT), macOS (CoreGraphics), and Linux (X11/Wayland).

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
}
