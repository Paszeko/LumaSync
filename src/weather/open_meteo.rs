//! Open-Meteo 48h hourly irradiance/cloud forecast client & one-shot IP geolocation.

use std::fs;
use std::path::Path;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};

use super::http::HttpClient;

const OPEN_METEO_TIMEOUT_MS: u32 = 8_000;
const GEOLOCATION_TIMEOUT_MS: u32 = 5_000;

/// Single hourly Open-Meteo sample normalized to UTC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HourlyForecast {
    pub time_utc: DateTime<Utc>,
    pub shortwave_radiation_wm2: f64,
    pub direct_radiation_wm2: f64,
    pub diffuse_radiation_wm2: f64,
    pub cloud_cover_pct: f64,
    pub cloud_cover_low_pct: f64,
    pub cloud_cover_mid_pct: f64,
    pub cloud_cover_high_pct: f64,
    pub visibility_m: f64,
    pub weather_code: u16,
}

#[derive(Debug, Deserialize)]
struct OpenMeteoResponse {
    hourly: OpenMeteoHourly,
}

#[derive(Debug, Deserialize)]
struct OpenMeteoHourly {
    time: Vec<String>,
    #[serde(default)]
    shortwave_radiation: Vec<Option<f64>>,
    #[serde(default)]
    direct_radiation: Vec<Option<f64>>,
    #[serde(default)]
    diffuse_radiation: Vec<Option<f64>>,
    #[serde(default)]
    cloud_cover: Vec<Option<f64>>,
    #[serde(default)]
    cloud_cover_low: Vec<Option<f64>>,
    #[serde(default)]
    cloud_cover_mid: Vec<Option<f64>>,
    #[serde(default)]
    cloud_cover_high: Vec<Option<f64>>,
    #[serde(default)]
    visibility: Vec<Option<f64>>,
    #[serde(default)]
    weather_code: Vec<Option<u16>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoCoordinates {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub city: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeoJsResponse {
    latitude: Option<String>,
    longitude: Option<String>,
    city: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IpApiResponse {
    status: Option<String>,
    lat: Option<f64>,
    lon: Option<f64>,
    city: Option<String>,
}

/// Builds the keyless Open-Meteo 48-hour forecast URL in UTC (`timezone=GMT`).
pub fn build_forecast_url(lat: f64, lon: f64) -> String {
    format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat:.4}&longitude={lon:.4}\
        &hourly=shortwave_radiation,direct_radiation,diffuse_radiation,\
        cloud_cover,cloud_cover_low,cloud_cover_mid,cloud_cover_high,visibility,weather_code\
        &forecast_days=2&timezone=GMT"
    )
}

/// Fetches and parses a 48h hourly forecast from Open-Meteo.
pub fn fetch_forecast(
    client: &dyn HttpClient,
    lat: f64,
    lon: f64,
) -> Result<Vec<HourlyForecast>, String> {
    let url = build_forecast_url(lat, lon);
    let body = client
        .get(&url, OPEN_METEO_TIMEOUT_MS)
        .map_err(|e| format!("Open-Meteo request failed: {e}"))?;
    parse_forecast_json(&body)
}

/// Parses Open-Meteo JSON into sorted UTC hourly entries.
pub fn parse_forecast_json(json_str: &str) -> Result<Vec<HourlyForecast>, String> {
    let parsed: OpenMeteoResponse =
        serde_json::from_str(json_str).map_err(|e| format!("Open-Meteo JSON parse error: {e}"))?;

    let h = parsed.hourly;
    let mut out = Vec::with_capacity(h.time.len());

    for (idx, ts_raw) in h.time.iter().enumerate() {
        let Some(time_utc) = parse_open_meteo_time(ts_raw) else {
            continue;
        };
        let get_f = |v: &[Option<f64>], default: f64| -> f64 {
            v.get(idx).and_then(|x| *x).unwrap_or(default)
        };
        let weather_code = h.weather_code.get(idx).and_then(|x| *x).unwrap_or(0);

        out.push(HourlyForecast {
            time_utc,
            shortwave_radiation_wm2: get_f(&h.shortwave_radiation, 0.0).max(0.0),
            direct_radiation_wm2: get_f(&h.direct_radiation, 0.0).max(0.0),
            diffuse_radiation_wm2: get_f(&h.diffuse_radiation, 0.0).max(0.0),
            cloud_cover_pct: get_f(&h.cloud_cover, 0.0).clamp(0.0, 100.0),
            cloud_cover_low_pct: get_f(&h.cloud_cover_low, 0.0).clamp(0.0, 100.0),
            cloud_cover_mid_pct: get_f(&h.cloud_cover_mid, 0.0).clamp(0.0, 100.0),
            cloud_cover_high_pct: get_f(&h.cloud_cover_high, 0.0).clamp(0.0, 100.0),
            visibility_m: get_f(&h.visibility, 20_000.0).max(0.0),
            weather_code,
        });
    }

    if out.is_empty() {
        return Err("Open-Meteo response contained no valid hourly entries".to_string());
    }
    out.sort_by_key(|entry| entry.time_utc);
    Ok(out)
}

fn parse_open_meteo_time(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M")
        .map(|naive| naive.and_utc())
        .ok()
}

/// Performs one-shot IP geolocation if `cache_path` does not already contain cached coordinates.
pub fn detect_location_once(client: &dyn HttpClient, cache_path: &Path) -> Option<GeoCoordinates> {
    if let Ok(raw) = fs::read_to_string(cache_path)
        && let Ok(coords) = serde_json::from_str::<GeoCoordinates>(&raw)
        && coords.latitude.is_finite()
        && coords.longitude.is_finite()
    {
        return Some(coords);
    }

    detect_location_fresh(client, cache_path)
}

/// Queries IP geolocation unconditionally (preferring HTTPS) and updates `cache_path`.
pub fn detect_location_fresh(client: &dyn HttpClient, cache_path: &Path) -> Option<GeoCoordinates> {
    let coords = fetch_geojs_https(client).or_else(|| fetch_ip_api_fallback(client))?;
    if let Some(parent) = cache_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&coords) {
        let _ = fs::write(cache_path, json);
    }
    Some(coords)
}

fn fetch_geojs_https(client: &dyn HttpClient) -> Option<GeoCoordinates> {
    let body = client
        .get(
            "https://get.geojs.io/v1/ip/geo.json",
            GEOLOCATION_TIMEOUT_MS,
        )
        .ok()?;
    let parsed: GeoJsResponse = serde_json::from_str(&body).ok()?;
    let lat: f64 = parsed.latitude?.trim().parse().ok()?;
    let lon: f64 = parsed.longitude?.trim().parse().ok()?;
    if !lat.is_finite() || !lon.is_finite() {
        return None;
    }
    Some(GeoCoordinates {
        latitude: lat.clamp(-89.9, 89.9),
        longitude: lon.clamp(-180.0, 180.0),
        city: parsed.city.filter(|c| !c.trim().is_empty()),
    })
}

fn fetch_ip_api_fallback(client: &dyn HttpClient) -> Option<GeoCoordinates> {
    let body = client
        .get(
            "http://ip-api.com/json/?fields=status,lat,lon,city",
            GEOLOCATION_TIMEOUT_MS,
        )
        .ok()?;
    let parsed: IpApiResponse = serde_json::from_str(&body).ok()?;
    if parsed.status.as_deref() != Some("success") {
        return None;
    }
    let lat = parsed.lat?;
    let lon = parsed.lon?;
    if !lat.is_finite() || !lon.is_finite() {
        return None;
    }
    Some(GeoCoordinates {
        latitude: lat.clamp(-89.9, 89.9),
        longitude: lon.clamp(-180.0, 180.0),
        city: parsed.city.filter(|c| !c.trim().is_empty()),
    })
}
