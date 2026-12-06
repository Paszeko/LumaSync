//! Offline NOAA solar position, sunrise, sunset, and civil twilight calculator.
//!
//! References: NOAA Solar Calculation Details (Meeus astronomical algorithms).

use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};

/// Zenith angle (degrees) for standard sunrise/sunset including refraction & solar radius.
pub const SUNRISE_SUNSET_ZENITH_DEG: f64 = 90.833;
/// Zenith angle (degrees) for civil twilight (-6 deg solar elevation).
pub const CIVIL_TWILIGHT_ZENITH_DEG: f64 = 96.0;

#[derive(Debug, Clone, PartialEq)]
pub struct SolarPosition {
    /// Apparent solar elevation in degrees (refraction-corrected).
    pub elevation_deg: f64,
    /// Solar azimuth in degrees clockwise from North (`0..360`).
    pub azimuth_deg: f64,
    /// Today's UTC sunrise (`None` during polar day/night).
    pub sunrise: Option<DateTime<Utc>>,
    /// Today's UTC sunset (`None` during polar day/night).
    pub sunset: Option<DateTime<Utc>>,
    /// Today's UTC civil dawn (-6 deg).
    pub civil_dawn: Option<DateTime<Utc>>,
    /// Today's UTC civil dusk (-6 deg).
    pub civil_dusk: Option<DateTime<Utc>>,
}

/// Computes Julian Day from a UTC `DateTime`.
pub fn julian_day(utc: DateTime<Utc>) -> f64 {
    let mut year = utc.year();
    let mut month = utc.month() as i32;
    let day = utc.day() as f64
        + (utc.hour() as f64
            + utc.minute() as f64 / 60.0
            + (utc.second() as f64 + utc.nanosecond() as f64 / 1e9) / 3600.0)
            / 24.0;

    if month <= 2 {
        year -= 1;
        month += 12;
    }

    let a = (year as f64 / 100.0).floor();
    let b = 2.0 - a + (a / 4.0).floor();

    (365.25 * (year as f64 + 4716.0)).floor() + (30.6001 * (month as f64 + 1.0)).floor() + day + b
        - 1524.5
}

struct SolarEphemeris {
    declination_rad: f64,
    eq_of_time_min: f64,
}

fn solar_ephemeris(jd: f64) -> SolarEphemeris {
    let t = (jd - 2_451_545.0) / 36_525.0;

    // Geometric mean longitude of the Sun (deg)
    let l0 = (280.46646 + t * (36000.76983 + 0.0003032 * t)).rem_euclid(360.0);
    // Geometric mean anomaly of the Sun (deg)
    let m = 357.52911 + t * (35999.05029 - 0.0001537 * t);
    let m_rad = m.to_radians();

    // Eccentricity of Earth's orbit
    let e = 0.016708634 - t * (0.000042037 + 0.0000001267 * t);

    // Sun's equation of center (deg)
    let c = m_rad.sin() * (1.914602 - t * (0.004817 + 0.000014 * t))
        + (2.0 * m_rad).sin() * (0.019993 - 0.000101 * t)
        + (3.0 * m_rad).sin() * 0.000289;

    // True & apparent longitude (deg)
    let true_long = l0 + c;
    let omega = 125.04 - 1934.136 * t;
    let app_long = true_long - 0.00569 - 0.00478 * omega.to_radians().sin();

    // Mean & corrected obliquity of the ecliptic (deg)
    let mean_obliq =
        23.0 + (26.0 + (21.448 - t * (46.8150 + t * (0.00059 - t * 0.001813))) / 60.0) / 60.0;
    let obliq_corr = mean_obliq + 0.00256 * omega.to_radians().cos();

    let obliq_rad = obliq_corr.to_radians();
    let app_long_rad = app_long.to_radians();

    let sin_decl = (obliq_rad.sin() * app_long_rad.sin()).clamp(-1.0, 1.0);
    let declination_rad = sin_decl.asin();

    let y = (obliq_rad / 2.0).tan().powi(2);
    let l0_rad = l0.to_radians();
    let eq_of_time_rad = y * (2.0 * l0_rad).sin() - 2.0 * e * m_rad.sin()
        + 4.0 * e * y * m_rad.sin() * (2.0 * l0_rad).cos()
        - 0.5 * y * y * (4.0 * l0_rad).sin()
        - 1.25 * e * e * (2.0 * m_rad).sin();
    let eq_of_time_min = 4.0 * eq_of_time_rad.to_degrees();

    SolarEphemeris {
        declination_rad,
        eq_of_time_min,
    }
}

fn atmospheric_refraction_deg(true_elevation_deg: f64) -> f64 {
    if true_elevation_deg > 85.0 {
        0.0
    } else if true_elevation_deg > 5.0 {
        let tan_e = true_elevation_deg.to_radians().tan();
        (58.1 / tan_e - 0.07 / tan_e.powi(3) + 0.000086 / tan_e.powi(5)) / 3600.0
    } else if true_elevation_deg > -0.575 {
        let e = true_elevation_deg;
        (1735.0 + e * (-518.2 + e * (103.4 + e * (-12.79 + e * 0.711)))) / 3600.0
    } else {
        let tan_e = true_elevation_deg.to_radians().tan();
        (-20.774 / tan_e) / 3600.0
    }
}

/// Computes instantaneous solar elevation & azimuth and the current UTC day's
/// sunrise, sunset, civil dawn, and civil dusk.
pub fn calculate_solar_position(utc: DateTime<Utc>, lat_deg: f64, lon_deg: f64) -> SolarPosition {
    let lat = lat_deg.clamp(-89.9, 89.9);
    let lat_rad = lat.to_radians();

    let jd = julian_day(utc);
    let eph = solar_ephemeris(jd);

    let utc_minutes = utc.hour() as f64 * 60.0
        + utc.minute() as f64
        + (utc.second() as f64 + utc.nanosecond() as f64 / 1e9) / 60.0;

    let true_solar_time_min = (utc_minutes + eph.eq_of_time_min + 4.0 * lon_deg).rem_euclid(1440.0);
    let mut hour_angle_deg = true_solar_time_min / 4.0 - 180.0;
    if hour_angle_deg < -180.0 {
        hour_angle_deg += 360.0;
    }
    let ha_rad = hour_angle_deg.to_radians();

    let cos_zenith = (lat_rad.sin() * eph.declination_rad.sin()
        + lat_rad.cos() * eph.declination_rad.cos() * ha_rad.cos())
    .clamp(-1.0, 1.0);
    let zenith_rad = cos_zenith.acos();
    let true_elevation_deg = 90.0 - zenith_rad.to_degrees();
    let elevation_deg = true_elevation_deg + atmospheric_refraction_deg(true_elevation_deg);

    let sin_zenith = zenith_rad.sin();
    let azimuth_deg = if sin_zenith.abs() < 1e-9 {
        180.0
    } else {
        let cos_az = ((lat_rad.sin() * cos_zenith - eph.declination_rad.sin())
            / (lat_rad.cos() * sin_zenith))
            .clamp(-1.0, 1.0);
        let az = cos_az.acos().to_degrees();
        if hour_angle_deg > 0.0 {
            (az + 180.0).rem_euclid(360.0)
        } else {
            (540.0 - az).rem_euclid(360.0)
        }
    };

    let (sunrise, sunset) = solve_day_events(utc, lat_deg, lon_deg, SUNRISE_SUNSET_ZENITH_DEG);
    let (civil_dawn, civil_dusk) =
        solve_day_events(utc, lat_deg, lon_deg, CIVIL_TWILIGHT_ZENITH_DEG);

    SolarPosition {
        elevation_deg,
        azimuth_deg,
        sunrise,
        sunset,
        civil_dawn,
        civil_dusk,
    }
}

fn solve_day_events(
    utc: DateTime<Utc>,
    lat_deg: f64,
    lon_deg: f64,
    zenith_deg: f64,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let day_start = match Utc.with_ymd_and_hms(utc.year(), utc.month(), utc.day(), 0, 0, 0) {
        chrono::LocalResult::Single(dt) => dt,
        _ => return (None, None),
    };
    let noon = day_start + Duration::hours(12);
    let rise = refine_event(day_start, noon, lat_deg, lon_deg, zenith_deg, true);
    let set = refine_event(day_start, noon, lat_deg, lon_deg, zenith_deg, false);
    (rise, set)
}

fn refine_event(
    day_start: DateTime<Utc>,
    initial_guess: DateTime<Utc>,
    lat_deg: f64,
    lon_deg: f64,
    zenith_deg: f64,
    is_rising: bool,
) -> Option<DateTime<Utc>> {
    // Two-pass NOAA refinement for sub-minute accuracy across longitudes.
    let mut mins = event_minutes_from_eph(initial_guess, lat_deg, lon_deg, zenith_deg, is_rising)?;
    let guess_dt = day_start + Duration::seconds((mins * 60.0).round() as i64);
    mins = event_minutes_from_eph(guess_dt, lat_deg, lon_deg, zenith_deg, is_rising)?;
    Some(day_start + Duration::seconds((mins * 60.0).round() as i64))
}

fn event_minutes_from_eph(
    dt: DateTime<Utc>,
    lat_deg: f64,
    lon_deg: f64,
    zenith_deg: f64,
    is_rising: bool,
) -> Option<f64> {
    let lat_rad = lat_deg.clamp(-89.9, 89.9).to_radians();
    let eph = solar_ephemeris(julian_day(dt));
    let cos_ha = (zenith_deg.to_radians().cos() / (lat_rad.cos() * eph.declination_rad.cos()))
        - lat_rad.tan() * eph.declination_rad.tan();

    if !(-1.0..=1.0).contains(&cos_ha) {
        return None;
    }

    let ha_deg = cos_ha.acos().to_degrees();
    let signed_ha = if is_rising { ha_deg } else { -ha_deg };
    let solar_noon_min = 720.0 - 4.0 * lon_deg - eph.eq_of_time_min;
    Some(solar_noon_min - signed_ha * 4.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, 0).unwrap()
    }

    #[test]
    fn warsaw_summer_and_winter_solstice() {
        // Warsaw: 52.2297 N, 21.0122 E
        // Summer solstice solar noon (~10:38 UTC): ~61.2 deg elevation
        let summer_noon = calculate_solar_position(utc(2026, 6, 21, 10, 38), 52.2297, 21.0122);
        assert!(
            (summer_noon.elevation_deg - 61.2).abs() < 0.6,
            "unexpected summer noon elevation: {}",
            summer_noon.elevation_deg
        );
        let rise = summer_noon.sunrise.expect("Warsaw summer sunrise");
        let set = summer_noon.sunset.expect("Warsaw summer sunset");
        // Approx 02:14 UTC sunrise and 19:01 UTC sunset
        assert!((rise.hour() as i32 * 60 + rise.minute() as i32 - 134).abs() <= 5);
        assert!((set.hour() as i32 * 60 + set.minute() as i32 - 1141).abs() <= 5);

        // Winter solstice solar noon (~10:34 UTC): ~14.3 deg elevation
        let winter_noon = calculate_solar_position(utc(2026, 12, 21, 10, 34), 52.2297, 21.0122);
        assert!(
            (winter_noon.elevation_deg - 14.3).abs() < 0.6,
            "unexpected winter noon elevation: {}",
            winter_noon.elevation_deg
        );
        let w_rise = winter_noon.sunrise.expect("Warsaw winter sunrise");
        let w_set = winter_noon.sunset.expect("Warsaw winter sunset");
        // Approx 06:43 UTC sunrise and 14:25 UTC sunset
        assert!((w_rise.hour() as i32 * 60 + w_rise.minute() as i32 - 403).abs() <= 5);
        assert!((w_set.hour() as i32 * 60 + w_set.minute() as i32 - 865).abs() <= 5);
    }

    #[test]
    fn equator_equinox_is_near_zenith_at_solar_noon() {
        let eq = calculate_solar_position(utc(2026, 3, 20, 12, 7), 0.0, 0.0);
        assert!(
            eq.elevation_deg > 89.0,
            "expected near-90 elevation at equator equinox, got {}",
            eq.elevation_deg
        );
        assert!(eq.sunrise.is_some() && eq.sunset.is_some());
    }

    #[test]
    fn arctic_polar_day_and_polar_night_return_none_events() {
        // Longyearbyen, Svalbard: 78.22 N, 15.63 E
        let polar_day_midnight = calculate_solar_position(utc(2026, 6, 21, 23, 0), 78.22, 15.63);
        assert!(polar_day_midnight.elevation_deg > 10.0);
        assert!(polar_day_midnight.sunrise.is_none());
        assert!(polar_day_midnight.sunset.is_none());

        let polar_night_noon = calculate_solar_position(utc(2026, 12, 21, 11, 0), 78.22, 15.63);
        assert!(polar_night_noon.elevation_deg < -10.0);
        assert!(polar_night_noon.sunrise.is_none());
        assert!(polar_night_noon.sunset.is_none());
    }
}
