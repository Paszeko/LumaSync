//! Supplemental Polish live weather observations from IMGW-PIB Public Synop API
//! (`https://danepubliczne.imgw.pl/api/data/synop`).

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::http::HttpClient;

pub const IMGW_SYNOP_URL: &str = "https://danepubliczne.imgw.pl/api/data/synop";
const IMGW_TIMEOUT_MS: u32 = 7_000;

/// Static coordinates of Polish IMGW-PIB synoptic stations (API JSON omits lat/lon).
#[derive(Debug, Clone, Copy)]
pub struct ImgwStation {
    pub id: &'static str,
    pub name: &'static str,
    pub lat: f64,
    pub lon: f64,
}

/// Representative catalog of IMGW-PIB synoptic stations across Poland.
pub const IMGW_STATIONS: &[ImgwStation] = &[
    ImgwStation {
        id: "12100",
        name: "Kołobrzeg",
        lat: 54.180,
        lon: 15.580,
    },
    ImgwStation {
        id: "12105",
        name: "Koszalin",
        lat: 54.205,
        lon: 16.155,
    },
    ImgwStation {
        id: "12115",
        name: "Ustka",
        lat: 54.588,
        lon: 16.854,
    },
    ImgwStation {
        id: "12120",
        name: "Łeba",
        lat: 54.753,
        lon: 17.535,
    },
    ImgwStation {
        id: "12125",
        name: "Lębork",
        lat: 54.553,
        lon: 17.756,
    },
    ImgwStation {
        id: "12135",
        name: "Hel",
        lat: 54.603,
        lon: 18.812,
    },
    ImgwStation {
        id: "12155",
        name: "Gdańsk",
        lat: 54.378,
        lon: 18.467,
    },
    ImgwStation {
        id: "12160",
        name: "Elbląg",
        lat: 54.173,
        lon: 19.431,
    },
    ImgwStation {
        id: "12185",
        name: "Kętrzyn",
        lat: 54.072,
        lon: 21.370,
    },
    ImgwStation {
        id: "12195",
        name: "Suwałki",
        lat: 54.131,
        lon: 22.949,
    },
    ImgwStation {
        id: "12200",
        name: "Świnoujście",
        lat: 53.916,
        lon: 14.233,
    },
    ImgwStation {
        id: "12205",
        name: "Szczecin",
        lat: 53.395,
        lon: 14.623,
    },
    ImgwStation {
        id: "12210",
        name: "Resko",
        lat: 53.770,
        lon: 15.417,
    },
    ImgwStation {
        id: "12215",
        name: "Szczecinek",
        lat: 53.708,
        lon: 16.711,
    },
    ImgwStation {
        id: "12230",
        name: "Piła",
        lat: 53.133,
        lon: 16.750,
    },
    ImgwStation {
        id: "12235",
        name: "Chojnice",
        lat: 53.715,
        lon: 17.532,
    },
    ImgwStation {
        id: "12250",
        name: "Toruń",
        lat: 53.042,
        lon: 18.590,
    },
    ImgwStation {
        id: "12270",
        name: "Mława",
        lat: 53.100,
        lon: 20.358,
    },
    ImgwStation {
        id: "12272",
        name: "Olsztyn",
        lat: 53.770,
        lon: 20.422,
    },
    ImgwStation {
        id: "12280",
        name: "Mikołajki",
        lat: 53.789,
        lon: 21.589,
    },
    ImgwStation {
        id: "12295",
        name: "Białystok",
        lat: 53.107,
        lon: 23.162,
    },
    ImgwStation {
        id: "12300",
        name: "Gorzów",
        lat: 52.742,
        lon: 15.276,
    },
    ImgwStation {
        id: "12310",
        name: "Słubice",
        lat: 52.348,
        lon: 14.620,
    },
    ImgwStation {
        id: "12330",
        name: "Poznań",
        lat: 52.417,
        lon: 16.835,
    },
    ImgwStation {
        id: "12345",
        name: "Koło",
        lat: 52.201,
        lon: 18.662,
    },
    ImgwStation {
        id: "12360",
        name: "Płock",
        lat: 52.588,
        lon: 19.726,
    },
    ImgwStation {
        id: "12375",
        name: "Warszawa",
        lat: 52.163,
        lon: 20.961,
    },
    ImgwStation {
        id: "12385",
        name: "Siedlce",
        lat: 52.180,
        lon: 22.245,
    },
    ImgwStation {
        id: "12399",
        name: "Terespol",
        lat: 52.079,
        lon: 23.621,
    },
    ImgwStation {
        id: "12400",
        name: "Zielona Góra",
        lat: 51.930,
        lon: 15.525,
    },
    ImgwStation {
        id: "12415",
        name: "Legnica",
        lat: 51.192,
        lon: 16.208,
    },
    ImgwStation {
        id: "12418",
        name: "Leszno",
        lat: 51.835,
        lon: 16.535,
    },
    ImgwStation {
        id: "12424",
        name: "Wrocław",
        lat: 51.103,
        lon: 16.900,
    },
    ImgwStation {
        id: "12435",
        name: "Kalisz",
        lat: 51.781,
        lon: 18.081,
    },
    ImgwStation {
        id: "12455",
        name: "Wieluń",
        lat: 51.211,
        lon: 18.557,
    },
    ImgwStation {
        id: "12465",
        name: "Łódź",
        lat: 51.722,
        lon: 19.398,
    },
    ImgwStation {
        id: "12469",
        name: "Sulejów",
        lat: 51.354,
        lon: 19.867,
    },
    ImgwStation {
        id: "12485",
        name: "Radom",
        lat: 51.389,
        lon: 21.112,
    },
    ImgwStation {
        id: "12488",
        name: "Kozienice",
        lat: 51.564,
        lon: 21.542,
    },
    ImgwStation {
        id: "12495",
        name: "Lublin",
        lat: 51.217,
        lon: 22.393,
    },
    ImgwStation {
        id: "12497",
        name: "Włodawa",
        lat: 51.553,
        lon: 23.530,
    },
    ImgwStation {
        id: "12500",
        name: "Jelenia Góra",
        lat: 50.900,
        lon: 15.788,
    },
    ImgwStation {
        id: "12510",
        name: "Śnieżka",
        lat: 50.736,
        lon: 15.740,
    },
    ImgwStation {
        id: "12520",
        name: "Kłodzko",
        lat: 50.437,
        lon: 16.614,
    },
    ImgwStation {
        id: "12530",
        name: "Opole",
        lat: 50.627,
        lon: 17.969,
    },
    ImgwStation {
        id: "12540",
        name: "Racibórz",
        lat: 50.062,
        lon: 18.190,
    },
    ImgwStation {
        id: "12550",
        name: "Częstochowa",
        lat: 50.812,
        lon: 19.092,
    },
    ImgwStation {
        id: "12560",
        name: "Katowice",
        lat: 50.241,
        lon: 19.033,
    },
    ImgwStation {
        id: "12566",
        name: "Kraków",
        lat: 50.078,
        lon: 19.802,
    },
    ImgwStation {
        id: "12570",
        name: "Kielce",
        lat: 50.811,
        lon: 20.692,
    },
    ImgwStation {
        id: "12575",
        name: "Tarnów",
        lat: 50.029,
        lon: 20.985,
    },
    ImgwStation {
        id: "12580",
        name: "Rzeszów",
        lat: 50.110,
        lon: 22.042,
    },
    ImgwStation {
        id: "12585",
        name: "Sandomierz",
        lat: 50.697,
        lon: 21.716,
    },
    ImgwStation {
        id: "12595",
        name: "Zamość",
        lat: 50.703,
        lon: 23.208,
    },
    ImgwStation {
        id: "12600",
        name: "Bielsko-Biała",
        lat: 49.807,
        lon: 19.002,
    },
    ImgwStation {
        id: "12625",
        name: "Zakopane",
        lat: 49.294,
        lon: 19.961,
    },
    ImgwStation {
        id: "12650",
        name: "Kasprowy Wierch",
        lat: 49.232,
        lon: 19.982,
    },
    ImgwStation {
        id: "12660",
        name: "Nowy Sącz",
        lat: 49.627,
        lon: 20.688,
    },
    ImgwStation {
        id: "12670",
        name: "Krosno",
        lat: 49.707,
        lon: 21.769,
    },
    ImgwStation {
        id: "12690",
        name: "Lesko",
        lat: 49.467,
        lon: 22.342,
    },
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImgwObservation {
    pub station_id: String,
    pub station_name: String,
    pub precipitation_mm: f64,
    pub humidity_pct: Option<f64>,
    pub pressure_hpa: Option<f64>,
    pub wind_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CachedStationId {
    latitude: f64,
    longitude: f64,
    station_id: String,
}

#[derive(Debug, Deserialize)]
struct RawSynopRecord {
    id_stacji: Option<String>,
    stacja: Option<String>,
    predkosc_wiatru: Option<String>,
    wilgotnosc_wzgledna: Option<String>,
    suma_opadu: Option<String>,
    cisnienie: Option<String>,
}

/// Checks whether `(lat, lon)` lies inside the Polish bounding box.
pub fn is_in_poland(lat: f64, lon: f64) -> bool {
    (49.0..=55.0).contains(&lat) && (14.0..=24.2).contains(&lon)
}

/// Great-circle Haversine distance in kilometers.
pub fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_KM: f64 = 6371.0;
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let r_lat1 = lat1.to_radians();
    let r_lat2 = lat2.to_radians();

    let a = (d_lat * 0.5).sin().powi(2) + r_lat1.cos() * r_lat2.cos() * (d_lon * 0.5).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).max(0.0).sqrt());
    EARTH_RADIUS_KM * c
}

/// Selects the nearest IMGW synoptic station using Haversine distance.
pub fn nearest_station(lat: f64, lon: f64) -> ImgwStation {
    IMGW_STATIONS
        .iter()
        .copied()
        .min_by(|a, b| {
            let da = haversine_km(lat, lon, a.lat, a.lon);
            let db = haversine_km(lat, lon, b.lat, b.lon);
            da.total_cmp(&db)
        })
        .unwrap_or(IMGW_STATIONS[0])
}

/// Resolves the nearest station ID, reusing `cache_path` when coordinates have not shifted significantly.
pub fn resolve_station_id(lat: f64, lon: f64, cache_path: &Path) -> String {
    if let Ok(raw) = fs::read_to_string(cache_path)
        && let Ok(cached) = serde_json::from_str::<CachedStationId>(&raw)
        && (cached.latitude - lat).abs() < 0.05
        && (cached.longitude - lon).abs() < 0.05
        && !cached.station_id.is_empty()
    {
        return cached.station_id;
    }

    let station = nearest_station(lat, lon);
    log::debug!(
        "Selected nearest IMGW station: {} ({})",
        station.name,
        station.id
    );
    let entry = CachedStationId {
        latitude: lat,
        longitude: lon,
        station_id: station.id.to_string(),
    };
    if let Some(parent) = cache_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&entry) {
        let _ = fs::write(cache_path, json);
    }
    entry.station_id
}

/// Fetches and extracts live observations for the nearest Polish synoptic station.
pub fn fetch_nearest_observation(
    client: &dyn HttpClient,
    lat: f64,
    lon: f64,
    station_cache_path: &Path,
) -> Result<ImgwObservation, String> {
    let station_id = resolve_station_id(lat, lon, station_cache_path);
    let body = client
        .get(IMGW_SYNOP_URL, IMGW_TIMEOUT_MS)
        .map_err(|e| format!("IMGW request failed: {e}"))?;
    parse_station_observation(&body, &station_id)
}

/// Parses the IMGW Synop JSON array and extracts the target `station_id`.
pub fn parse_station_observation(
    json_str: &str,
    station_id: &str,
) -> Result<ImgwObservation, String> {
    let records: Vec<RawSynopRecord> =
        serde_json::from_str(json_str).map_err(|e| format!("IMGW JSON parse error: {e}"))?;

    let rec = records
        .into_iter()
        .find(|r| r.id_stacji.as_deref() == Some(station_id))
        .ok_or_else(|| format!("IMGW station {station_id} not found in response"))?;

    let parse_opt = |s: Option<String>| -> Option<f64> {
        s.and_then(|v| v.trim().replace(',', ".").parse::<f64>().ok())
    };

    Ok(ImgwObservation {
        station_id: station_id.to_string(),
        station_name: rec.stacja.unwrap_or_else(|| station_id.to_string()),
        precipitation_mm: parse_opt(rec.suma_opadu).unwrap_or(0.0).max(0.0),
        humidity_pct: parse_opt(rec.wilgotnosc_wzgledna),
        pressure_hpa: parse_opt(rec.cisnienie),
        wind_ms: parse_opt(rec.predkosc_wiatru),
    })
}
