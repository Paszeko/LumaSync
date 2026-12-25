//! Weather provider abstraction, 48h disk/RAM cache, and outdoor illuminance (lux) model.

pub mod http;
pub mod imgw;
pub mod open_meteo;

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{Config, default_cache_dir};
use http::HttpClient;
use imgw::{ImgwObservation, fetch_nearest_observation, is_in_poland};
use open_meteo::{HourlyForecast, fetch_forecast};

/// Combined instantaneous weather sample for lux estimation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeatherSample {
    pub forecast: HourlyForecast,
    pub imgw: Option<ImgwObservation>,
    pub from_cache: bool,
}

/// Output of the outdoor illuminance estimator.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LuxEstimate {
    pub lux: f64,
    pub is_offline_fallback: bool,
    pub storm_corrected: bool,
}

/// Pluggable weather source (test helper around `CachedWeatherProvider::refresh_payload`).
#[cfg(test)]
pub trait WeatherProvider: Send + Sync {
    fn get_sample(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        cfg: &Config,
        force_refresh: bool,
    ) -> Option<WeatherSample>;
}

/// Cached 48-hour Open-Meteo hourly forecast plus latest IMGW-PIB synop observation.
/// Stored in RAM so every evaluation tick can re-interpolate for live `Utc::now()`
/// and expire stale IMGW readings without issuing network requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedForecastPayload {
    fetched_at_utc: DateTime<Utc>,
    #[serde(default)]
    imgw_fetched_at_utc: Option<DateTime<Utc>>,
    latitude: f64,
    longitude: f64,
    hourly: Vec<HourlyForecast>,
    imgw: Option<ImgwObservation>,
}

impl CachedForecastPayload {
    /// Checks whether this payload matches `(lat, lon)` within ~5 km.
    pub fn matches_location(&self, lat: f64, lon: f64) -> bool {
        (self.latitude - lat).abs() < 0.05 && (self.longitude - lon).abs() < 0.05
    }

    /// Interpolates the 48h hourly array at live `now` and attaches IMGW only if within TTL.
    pub fn sample_at(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        from_cache: bool,
    ) -> Option<WeatherSample> {
        if !self.matches_location(lat, lon) {
            return None;
        }
        let forecast = interpolate_hourly(&self.hourly, now)?;
        let imgw = fresh_imgw(self, now);
        Some(WeatherSample {
            forecast,
            imgw,
            from_cache,
        })
    }
}

const IMGW_MAX_AGE_MINUTES: i64 = 75;

fn fresh_imgw(payload: &CachedForecastPayload, now: DateTime<Utc>) -> Option<ImgwObservation> {
    let obs = payload.imgw.as_ref()?;
    let stamp = payload
        .imgw_fetched_at_utc
        .unwrap_or(payload.fetched_at_utc);
    ((now - stamp) <= Duration::minutes(IMGW_MAX_AGE_MINUTES)).then(|| obs.clone())
}

/// Cached Open-Meteo + IMGW-PIB weather provider with 48h offline fallback.
pub struct CachedWeatherProvider<C: HttpClient> {
    client: C,
    cache_dir: PathBuf,
    ram_cache: Mutex<Option<CachedForecastPayload>>,
}

impl<C: HttpClient> CachedWeatherProvider<C> {
    pub fn new(client: C, cache_dir: PathBuf) -> Self {
        Self {
            client,
            cache_dir,
            ram_cache: Mutex::new(None),
        }
    }

    pub fn with_default_cache(client: C) -> Self {
        Self::new(client, default_cache_dir())
    }

    /// Reads an existing 48h disk cache payload synchronously without performing any network I/O
    /// (used at startup to avoid an overcast Light->Dark flash before the first HTTP refresh).
    pub fn load_cached_payload_sync(
        &self,
        lat: f64,
        lon: f64,
        cfg: &Config,
    ) -> Option<CachedForecastPayload> {
        if !cfg.weather.enabled {
            return None;
        }
        let payload = self.load_disk_cache()?;
        if !payload.matches_location(lat, lon) {
            return None;
        }
        if let Ok(mut guard) = self.ram_cache.lock() {
            *guard = Some(payload.clone());
        }
        Some(payload)
    }

    /// Reads an existing disk cache sample synchronously at `now` without network I/O.
    #[cfg(test)]
    pub fn load_cached_sample_sync(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        cfg: &Config,
    ) -> Option<WeatherSample> {
        let payload = self.load_cached_payload_sync(lat, lon, cfg)?;
        payload.sample_at(lat, lon, now, true)
    }

    /// Refreshes the 48h forecast bundle when stale or forced, falling back to cached disk/RAM
    /// data if the network is unavailable. Returns `(payload, from_cache)`.
    pub fn refresh_payload(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        cfg: &Config,
        force_refresh: bool,
    ) -> Option<(CachedForecastPayload, bool)> {
        if !cfg.weather.enabled {
            return None;
        }

        let max_age = Duration::minutes(i64::from(cfg.weather.refresh_interval_minutes));

        let mut cached = self
            .ram_cache
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.load_disk_cache());

        let is_fresh = cached.as_ref().is_some_and(|c| {
            !force_refresh && c.matches_location(lat, lon) && (now - c.fetched_at_utc) < max_age
        });

        let mut from_cache = is_fresh;
        if !is_fresh {
            match fetch_forecast(&self.client, lat, lon) {
                Ok(hourly) => {
                    let imgw = if cfg.weather.enable_imgw_poland && is_in_poland(lat, lon) {
                        match fetch_nearest_observation(
                            &self.client,
                            lat,
                            lon,
                            &self.station_cache_path(),
                        ) {
                            Ok(obs) => Some(obs),
                            Err(err) => {
                                log::warn!("IMGW-PIB fetch skipped: {err}");
                                None
                            }
                        }
                    } else {
                        None
                    };

                    let payload = CachedForecastPayload {
                        fetched_at_utc: now,
                        imgw_fetched_at_utc: imgw.as_ref().map(|_| now),
                        latitude: lat,
                        longitude: lon,
                        hourly,
                        imgw,
                    };
                    self.save_disk_cache(&payload);
                    if let Ok(mut guard) = self.ram_cache.lock() {
                        *guard = Some(payload.clone());
                    }
                    cached = Some(payload);
                    from_cache = false;
                }
                Err(err) => {
                    log::warn!(
                        "Weather refresh failed ({err}); attempting cached forecast fallback"
                    );
                    from_cache = true;
                }
            }
        }

        let payload = cached?;
        if !payload.matches_location(lat, lon) {
            return None;
        }
        Some((payload, from_cache))
    }

    fn weather_cache_path(&self) -> PathBuf {
        self.cache_dir.join("weather_cache.json")
    }

    fn station_cache_path(&self) -> PathBuf {
        self.cache_dir.join("imgw_station.json")
    }

    fn load_disk_cache(&self) -> Option<CachedForecastPayload> {
        let raw = fs::read_to_string(self.weather_cache_path()).ok()?;
        serde_json::from_str::<CachedForecastPayload>(&raw).ok()
    }

    fn save_disk_cache(&self, payload: &CachedForecastPayload) {
        let _ = fs::create_dir_all(&self.cache_dir);
        if let Ok(json) = serde_json::to_string(payload) {
            let _ = fs::write(self.weather_cache_path(), json);
        }
    }
}

#[cfg(test)]
impl<C: HttpClient> WeatherProvider for CachedWeatherProvider<C> {
    fn get_sample(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        cfg: &Config,
        force_refresh: bool,
    ) -> Option<WeatherSample> {
        let (payload, from_cache) = self.refresh_payload(lat, lon, now, cfg, force_refresh)?;
        payload.sample_at(lat, lon, now, from_cache)
    }
}

/// Linearly interpolates between adjacent hourly Open-Meteo entries (up to 3h gap).
pub fn interpolate_hourly(hourly: &[HourlyForecast], now: DateTime<Utc>) -> Option<HourlyForecast> {
    if hourly.is_empty() {
        return None;
    }

    let first = &hourly[0];
    let last = &hourly[hourly.len() - 1];
    if now <= first.time_utc {
        return ((first.time_utc - now) <= Duration::hours(3)).then(|| first.clone());
    }
    if now >= last.time_utc {
        return ((now - last.time_utc) <= Duration::hours(3)).then(|| last.clone());
    }

    for pair in hourly.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        if now >= a.time_utc && now <= b.time_utc {
            let span = (b.time_utc - a.time_utc).num_seconds() as f64;
            let t = if span > 0.0 {
                ((now - a.time_utc).num_seconds() as f64 / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let lerp = |x: f64, y: f64| x + (y - x) * t;
            return Some(HourlyForecast {
                time_utc: now,
                shortwave_radiation_wm2: lerp(a.shortwave_radiation_wm2, b.shortwave_radiation_wm2),
                direct_radiation_wm2: lerp(a.direct_radiation_wm2, b.direct_radiation_wm2),
                diffuse_radiation_wm2: lerp(a.diffuse_radiation_wm2, b.diffuse_radiation_wm2),
                cloud_cover_pct: lerp(a.cloud_cover_pct, b.cloud_cover_pct),
                cloud_cover_low_pct: lerp(a.cloud_cover_low_pct, b.cloud_cover_low_pct),
                cloud_cover_mid_pct: lerp(a.cloud_cover_mid_pct, b.cloud_cover_mid_pct),
                cloud_cover_high_pct: lerp(a.cloud_cover_high_pct, b.cloud_cover_high_pct),
                visibility_m: lerp(a.visibility_m, b.visibility_m),
                weather_code: if t < 0.5 {
                    a.weather_code
                } else {
                    b.weather_code
                },
            });
        }
    }
    None
}

/// Estimates outdoor horizontal illuminance (lux) from irradiance, cloud layers,
/// visibility, WMO weather code, and live IMGW-PIB observations.
pub fn estimate_lux(sample: Option<&WeatherSample>, solar_elevation_deg: f64) -> LuxEstimate {
    if solar_elevation_deg <= -6.0 {
        return LuxEstimate {
            lux: 0.0,
            is_offline_fallback: sample.is_none(),
            storm_corrected: false,
        };
    }

    let Some(sample) = sample else {
        return LuxEstimate {
            lux: offline_clear_sky_lux(solar_elevation_deg),
            is_offline_fallback: true,
            storm_corrected: false,
        };
    };

    let f = &sample.forecast;
    let e_base = f.shortwave_radiation_wm2.max(0.0) * 115.0;

    // Low stratus/nimbostratus attenuation without penalizing thin high cirrus.
    let k_low = 1.0 - 0.25 * ((f.cloud_cover_low_pct - 70.0).max(0.0) / 30.0);

    // Fog/mist attenuation when visibility drops below 2000 m.
    let k_vis = (0.65 + 0.35 * (f.visibility_m / 2000.0)).clamp(0.65, 1.0);

    // WMO weather code attenuation.
    let k_wmo = match f.weather_code {
        0..=3 => 1.0,
        45..=57 => 0.85,
        61..=77 | 80..=86 => 0.72,
        95..=99 => 0.50,
        _ => 0.90,
    };

    // IMGW-PIB live synop correction: catch sudden local storms missed by hourly forecast.
    // Note: IMGW `suma_opadu` is cumulative daily precipitation (reset at 06:00 UTC), so
    // require elevated relative humidity (>= 82%) alongside >= 2.0 mm to avoid false storm
    // darkening on a dry, sunny afternoon following morning rain.
    let mut storm_corrected = false;
    let k_imgw = if let Some(obs) = &sample.imgw {
        let heavy_precip =
            obs.precipitation_mm >= 2.0 && obs.humidity_pct.is_none_or(|h| h >= 82.0);
        let storm_front = obs.precipitation_mm >= 0.5
            && obs.pressure_hpa.is_some_and(|p| p < 1002.0)
            && obs.humidity_pct.is_some_and(|h| h >= 90.0);
        if (heavy_precip || storm_front) && f.weather_code <= 3 {
            storm_corrected = true;
            0.65
        } else {
            1.0
        }
    } else {
        1.0
    };

    let lux = (e_base * k_low * k_vis * k_wmo * k_imgw).max(0.0);
    LuxEstimate {
        lux,
        is_offline_fallback: false,
        storm_corrected,
    }
}

/// Pure offline clear-sky illuminance fallback when weather cache/network are unavailable.
pub fn offline_clear_sky_lux(solar_elevation_deg: f64) -> f64 {
    if solar_elevation_deg <= 0.0 {
        0.0
    } else {
        120_000.0 * solar_elevation_deg.to_radians().sin().powf(1.15)
    }
}

#[cfg(test)]
mod tests {
    use super::http::HttpError;
    use super::*;
    use chrono::TimeZone;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockHttpClient {
        responses: HashMap<String, Result<String, HttpError>>,
        calls: AtomicUsize,
    }

    impl MockHttpClient {
        fn new(responses: HashMap<String, Result<String, HttpError>>) -> Self {
            Self {
                responses,
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl HttpClient for MockHttpClient {
        fn get(&self, url: &str, _timeout_ms: u32) -> Result<String, HttpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            for (needle, res) in &self.responses {
                if url.contains(needle) {
                    return res.clone();
                }
            }
            Err(HttpError::HttpStatus(404))
        }
    }

    const SAMPLE_OPEN_METEO_JSON: &str = r#"{
        "hourly": {
            "time": ["2026-06-21T11:00", "2026-06-21T12:00", "2026-06-21T13:00"],
            "shortwave_radiation": [350.0, 420.0, 400.0],
            "direct_radiation": [150.0, 210.0, 190.0],
            "diffuse_radiation": [200.0, 210.0, 210.0],
            "cloud_cover": [85.0, 90.0, 80.0],
            "cloud_cover_low": [0.0, 0.0, 0.0],
            "cloud_cover_mid": [15.0, 20.0, 10.0],
            "cloud_cover_high": [95.0, 95.0, 90.0],
            "visibility": [24000.0, 24000.0, 24000.0],
            "weather_code": [2, 2, 2]
        }
    }"#;

    const SAMPLE_IMGW_JSON: &str = r#"[
        {
            "id_stacji": "12375",
            "stacja": "Warszawa",
            "predkosc_wiatru": "4",
            "wilgotnosc_wzgledna": "94",
            "suma_opadu": "3.2",
            "cisnienie": "998.5"
        },
        {
            "id_stacji": "12566",
            "stacja": "Kraków",
            "predkosc_wiatru": "2",
            "wilgotnosc_wzgledna": "60",
            "suma_opadu": "0",
            "cisnienie": "1015.2"
        }
    ]"#;

    #[test]
    fn nearest_imgw_stations_match_major_polish_cities() {
        assert_eq!(imgw::nearest_station(52.2297, 21.0122).id, "12375"); // Warszawa
        assert_eq!(imgw::nearest_station(50.0647, 19.9450).id, "12566"); // Kraków
        assert_eq!(imgw::nearest_station(54.3520, 18.6466).id, "12155"); // Gdańsk
    }

    #[test]
    fn lux_distinguishes_june_cirrus_from_december_nimbostratus_and_imgw_storm() {
        // High thin cirrus in June noon (~360 W/m2 -> ~41,400 lx)
        let june_cirrus = WeatherSample {
            forecast: HourlyForecast {
                time_utc: Utc.with_ymd_and_hms(2026, 6, 21, 12, 0, 0).unwrap(),
                shortwave_radiation_wm2: 360.0,
                direct_radiation_wm2: 140.0,
                diffuse_radiation_wm2: 220.0,
                cloud_cover_pct: 95.0,
                cloud_cover_low_pct: 0.0,
                cloud_cover_mid_pct: 10.0,
                cloud_cover_high_pct: 95.0,
                visibility_m: 24_000.0,
                weather_code: 2,
            },
            imgw: None,
            from_cache: false,
        };
        let cirrus_est = estimate_lux(Some(&june_cirrus), 60.0);
        assert!(cirrus_est.lux > 35_000.0 && cirrus_est.lux < 45_000.0);
        assert!(!cirrus_est.storm_corrected);

        // Thick nimbostratus in December at 14:30 (~28 W/m2, 100% low cloud, rain WMO 63 -> < 2,500 lx)
        let dec_nimbostratus = WeatherSample {
            forecast: HourlyForecast {
                time_utc: Utc.with_ymd_and_hms(2026, 12, 6, 13, 30, 0).unwrap(),
                shortwave_radiation_wm2: 28.0,
                direct_radiation_wm2: 2.0,
                diffuse_radiation_wm2: 26.0,
                cloud_cover_pct: 100.0,
                cloud_cover_low_pct: 100.0,
                cloud_cover_mid_pct: 90.0,
                cloud_cover_high_pct: 60.0,
                visibility_m: 1500.0,
                weather_code: 63,
            },
            imgw: None,
            from_cache: false,
        };
        let dec_est = estimate_lux(Some(&dec_nimbostratus), 5.0);
        assert!(dec_est.lux < 2_500.0, "got {} lx", dec_est.lux);

        // IMGW live heavy precipitation corrects mild Open-Meteo code
        let mut storm_lag = june_cirrus;
        storm_lag.forecast.shortwave_radiation_wm2 = 120.0;
        storm_lag.imgw = Some(imgw::parse_station_observation(SAMPLE_IMGW_JSON, "12375").unwrap());
        let storm_est = estimate_lux(Some(&storm_lag), 35.0);
        assert!(storm_est.storm_corrected);
        assert!((storm_est.lux - 120.0 * 115.0 * 0.65).abs() < 1.0);

        // Offline clear-sky fallback
        let off = estimate_lux(None, 30.0);
        assert!(off.is_offline_fallback);
        assert!(off.lux > 40_000.0);
        assert_eq!(estimate_lux(None, -1.0).lux, 0.0);
    }

    #[test]
    fn provider_caches_on_disk_and_survives_network_failure() {
        let dir = std::env::temp_dir().join(format!(
            "lumasync_weather_test_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mut map = HashMap::new();
        map.insert(
            "open-meteo.com".to_string(),
            Ok(SAMPLE_OPEN_METEO_JSON.to_string()),
        );
        map.insert("imgw.pl".to_string(), Ok(SAMPLE_IMGW_JSON.to_string()));

        let client = MockHttpClient::new(map);
        let provider = CachedWeatherProvider::new(client, dir.clone());
        let cfg = Config::default();
        let t1 = Utc.with_ymd_and_hms(2026, 6, 21, 11, 30, 0).unwrap();

        let s1 = provider
            .get_sample(52.2297, 21.0122, t1, &cfg, false)
            .expect("initial fetch");
        assert!(!s1.from_cache);
        // Interpolated midpoint between 350 and 420 -> 385 W/m2
        assert!((s1.forecast.shortwave_radiation_wm2 - 385.0).abs() < 1e-6);
        assert_eq!(
            s1.imgw.as_ref().map(|i| i.station_id.as_str()),
            Some("12375")
        );
        assert_eq!(provider.client.calls.load(Ordering::SeqCst), 2);

        // Second call within refresh_interval uses cache with zero HTTP calls
        let t2 = Utc.with_ymd_and_hms(2026, 6, 21, 12, 0, 0).unwrap();
        let s2 = provider
            .get_sample(52.2297, 21.0122, t2, &cfg, false)
            .expect("cached hit");
        assert!(s2.from_cache);
        assert_eq!(provider.client.calls.load(Ordering::SeqCst), 2);

        // Offline provider reading same disk cache still returns forecast when network errors out
        let failing_provider =
            CachedWeatherProvider::new(MockHttpClient::new(HashMap::new()), dir.clone());
        let s3 = failing_provider
            .get_sample(52.2297, 21.0122, t2, &cfg, true)
            .expect("stale disk cache fallback");
        assert!((s3.forecast.shortwave_radiation_wm2 - 420.0).abs() < 1e-6);

        // Synchronous startup cache load succeeds with zero HTTP calls while IMGW is fresh (30 min old)
        let sync_fresh = failing_provider
            .load_cached_sample_sync(52.2297, 21.0122, t2, &cfg)
            .expect("sync fresh cache");
        assert!(sync_fresh.from_cache);
        assert!(sync_fresh.imgw.is_some());

        // After 90 minutes (> 75 min TTL), IMGW storm observation expires while Open-Meteo remains valid
        let t_late = Utc.with_ymd_and_hms(2026, 6, 21, 13, 0, 0).unwrap();
        let sync_stale_imgw = failing_provider
            .load_cached_sample_sync(52.2297, 21.0122, t_late, &cfg)
            .expect("sync stale-imgw cache");
        assert!(sync_stale_imgw.imgw.is_none());
        assert!((sync_stale_imgw.forecast.shortwave_radiation_wm2 - 400.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_payload_reinterpolates_live_without_network_and_expires_imgw() {
        let dir = std::env::temp_dir().join(format!(
            "lumasync_live_interp_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mut map = HashMap::new();
        map.insert(
            "open-meteo.com".to_string(),
            Ok(SAMPLE_OPEN_METEO_JSON.to_string()),
        );
        map.insert("imgw.pl".to_string(), Ok(SAMPLE_IMGW_JSON.to_string()));

        let provider = CachedWeatherProvider::new(MockHttpClient::new(map), dir.clone());
        let cfg = Config::default();

        // Fetch once at 11:00 UTC (350 W/m2)
        let t_fetch = Utc.with_ymd_and_hms(2026, 6, 21, 11, 0, 0).unwrap();
        let (payload, from_cache) = provider
            .refresh_payload(52.2297, 21.0122, t_fetch, &cfg, false)
            .expect("initial payload");
        assert!(!from_cache);
        assert_eq!(provider.client.calls.load(Ordering::SeqCst), 2);

        // Live evaluation at 11:00 -> 350 W/m2, IMGW fresh
        let s0 = payload
            .sample_at(52.2297, 21.0122, t_fetch, false)
            .expect("sample at 11:00");
        assert!((s0.forecast.shortwave_radiation_wm2 - 350.0).abs() < 1e-6);
        assert!(s0.imgw.is_some());

        // Live evaluation 60 min later (12:00 UTC) -> 420 W/m2 (zero HTTP calls!)
        let t_plus_60 = Utc.with_ymd_and_hms(2026, 6, 21, 12, 0, 0).unwrap();
        let s1 = payload
            .sample_at(52.2297, 21.0122, t_plus_60, true)
            .expect("sample at 12:00");
        assert!((s1.forecast.shortwave_radiation_wm2 - 420.0).abs() < 1e-6);
        assert!(s1.imgw.is_some());

        // Live evaluation 120 min later (13:00 UTC) -> 400 W/m2, IMGW expired (> 75 min)
        let t_plus_120 = Utc.with_ymd_and_hms(2026, 6, 21, 13, 0, 0).unwrap();
        let s2 = payload
            .sample_at(52.2297, 21.0122, t_plus_120, true)
            .expect("sample at 13:00");
        assert!((s2.forecast.shortwave_radiation_wm2 - 400.0).abs() < 1e-6);
        assert!(s2.imgw.is_none());
        assert_eq!(provider.client.calls.load(Ordering::SeqCst), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imgw_daily_precipitation_does_not_darken_dry_sunny_afternoon() {
        let dry_after_morning_rain = WeatherSample {
            forecast: HourlyForecast {
                time_utc: Utc.with_ymd_and_hms(2026, 6, 21, 14, 0, 0).unwrap(),
                shortwave_radiation_wm2: 300.0,
                direct_radiation_wm2: 200.0,
                diffuse_radiation_wm2: 100.0,
                cloud_cover_pct: 20.0,
                cloud_cover_low_pct: 10.0,
                cloud_cover_mid_pct: 10.0,
                cloud_cover_high_pct: 0.0,
                visibility_m: 24_000.0,
                weather_code: 1,
            },
            imgw: Some(ImgwObservation {
                station_id: "12375".to_string(),
                station_name: "Warszawa".to_string(),
                precipitation_mm: 4.5, // morning rain still in daily cumulative sum
                humidity_pct: Some(55.0), // now dry & sunny
                pressure_hpa: Some(1018.0),
                wind_ms: Some(3.0),
            }),
            from_cache: false,
        };
        let est = estimate_lux(Some(&dry_after_morning_rain), 45.0);
        assert!(!est.storm_corrected);
        assert!((est.lux - 300.0 * 115.0).abs() < 1.0);
    }
}
