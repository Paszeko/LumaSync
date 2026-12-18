//! Configuration schema, `%APPDATA%\LumaSync\config.toml` loader,
//! auto-generation, invariant clamping, and malformed-file recovery.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::NaiveTime;
use serde::{Deserialize, Serialize};

/// Commented default `config.toml` written on first run if absent.
pub const DEFAULT_CONFIG_TEMPLATE: &str = r#"# LumaSync configuration file
# Changes can be applied without restarting via Tray -> Reload Config.

[general]
evaluation_interval_secs = 60          # Main state evaluation timer (seconds)
log_level = "info"                     # error | warn | info | debug

[location]
latitude = 52.2297                     # Default: Warsaw, PL
longitude = 21.0122
auto_detect = false                    # One-shot IP geolocation if true (cached locally)

[weather]
enabled = true
refresh_interval_minutes = 150         # 2.5h refresh (48h forecast cached on disk)
enable_imgw_poland = true              # Live IMGW-PIB synop correction inside Poland
dark_threshold_lux = 4500.0            # Daytime dark trigger (~40 W/m2 GHI)
light_threshold_lux = 8000.0           # Daytime light recovery (~70 W/m2 GHI)
debounce_minutes = 10                  # Continuous minutes below dark threshold

[theme]
mode = "auto"                          # auto | force_light | force_dark
affect_apps = true                     # Windows AppsUseLightTheme
affect_system = true                   # Windows SystemUsesLightTheme (taskbar/shell)
light_wallpaper = ""                   # Optional path to Light Mode wallpaper
dark_wallpaper = ""                    # Optional path to Dark Mode wallpaper

[circadian]
enabled = true
day_kelvin = 6500
overcast_day_kelvin = 5800             # Mild warming during weather-triggered Dark Mode
twilight_kelvin = 3600                 # Civil twilight (-6 deg solar elevation)
presleep_kelvin = 2700                 # Target at sleep_time (DLMO ramp starts 3h prior)
night_kelvin = 2100                    # Deep night (1900-2300K; GDI cap 3300K unless unlocked)
sleep_time = "23:00"                   # Local HH:MM
wake_time = "07:00"                    # Local HH:MM
dlmo_lead_minutes = 180                # 3h pre-sleep DLMO ramp (Brown et al. 2022 / CIE TN 015)
golden_hour_elevation_deg = 6.0        # Solar elevation where sunset warming begins
ramp_duration_ms = 3000                # Smooth transition duration on startup/toggle/resume
min_kelvin_delta = 30                  # Throttle gamma LUT updates during tracking

[room_light]
mode = "off"                           # off | warm | neutral (evening/night room ceiling light)
default_preset = "warm"                # Preset used by 1-click Light Room toggle (warm | neutral)
auto_reset_at_dawn = true              # Automatically reset to off after sunrise
warm_evening_kelvin = 3800             # Warm chandelier (2700-3000K): evening target
warm_night_kelvin = 3300               # Warm chandelier: pre-sleep/night (100% GDI-safe)
warm_overcast_kelvin = 4600            # Warm chandelier during dark overcast daytime
warm_brightness_factor = 0.50          # Evening DDC floor (compensates LUT transmittance loss)
warm_night_brightness_factor = 0.42    # Pre-sleep/night DDC floor under warm chandelier
warm_theme = "keep_auto"               # keep_auto | force_dark | force_light
neutral_evening_kelvin = 4800          # Neutral chandelier (3500-4500K): evening target
neutral_night_kelvin = 4200            # Neutral chandelier: pre-sleep/night
neutral_overcast_kelvin = 5400         # Neutral chandelier during dark overcast daytime
neutral_brightness_factor = 0.65       # Evening DDC floor under neutral chandelier
neutral_night_brightness_factor = 0.55 # Pre-sleep/night DDC floor under neutral chandelier
neutral_theme = "force_light"          # keep_auto | force_dark | force_light

[pause]
pause_on_fullscreen = true             # Pause filter on fullscreen/D3D/borderless apps
pause_on_game_paths = true             # Pause when active window runs from Steam/Epic/GOG/Riot/Xbox etc.
boost_ddc_on_pause = true              # Lift DDC brightness to game_brightness_factor during games/fullscreen
game_kelvin = 5600                     # Evening game color temp (5500-5800K: natural colors, lower melanopic blue)
game_brightness_factor = 0.65          # Dark-room game brightness (~65% of monitor min..max range, ~70-85 nits)
freeze_ddc_on_pause = true             # Freeze DDC updates when boost_ddc_on_pause = false (or in excluded apps)
excluded_processes = ["Photoshop.exe", "Lightroom.exe", "Resolve.exe"]

[ddc]
enabled = true
sunny_brightness = 85                  # 75-90%
overcast_brightness = 48               # 40-55%
night_brightness = 20                  # 15-25%
min_delta_percent = 2                  # Deadband against I2C spam & NVRAM wear
min_command_spacing_ms = 60            # Minimum spacing (>= 50 ms) between I2C calls

# Optional per-monitor DDC profiles keyed by DISPLAYCONFIG monitorDevicePath
# [[ddc.monitors]]
# id = "\\\\?\\DISPLAY#DELA1B2#..."
# friendly_name = "DELL U2723QE"
# enabled = true
# min_brightness = 15
# max_brightness = 90
# offset = 0
"#;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub location: LocationConfig,
    pub weather: WeatherConfig,
    pub theme: ThemeConfig,
    pub circadian: CircadianConfig,
    pub room_light: RoomLightConfig,
    pub pause: PauseConfig,
    pub ddc: DdcConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub evaluation_interval_secs: u32,
    pub log_level: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocationConfig {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub auto_detect: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WeatherConfig {
    pub enabled: bool,
    pub refresh_interval_minutes: u32,
    pub enable_imgw_poland: bool,
    pub dark_threshold_lux: f64,
    pub light_threshold_lux: f64,
    pub debounce_minutes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    Auto,
    ForceLight,
    ForceDark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub mode: ThemeMode,
    pub affect_apps: bool,
    pub affect_system: bool,
    pub light_wallpaper: String,
    pub dark_wallpaper: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CircadianConfig {
    pub enabled: bool,
    pub day_kelvin: u32,
    pub overcast_day_kelvin: u32,
    pub twilight_kelvin: u32,
    pub presleep_kelvin: u32,
    pub night_kelvin: u32,
    pub sleep_time: String,
    pub wake_time: String,
    pub dlmo_lead_minutes: u32,
    pub golden_hour_elevation_deg: f64,
    pub ramp_duration_ms: u32,
    pub min_kelvin_delta: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomLightMode {
    #[default]
    Off,
    Warm,
    Neutral,
}

impl RoomLightMode {
    pub fn is_lit(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Off => "Dark Room",
            Self::Warm => "Warm",
            Self::Neutral => "Neutral",
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn tooltip_tag(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Warm => Some("Warm Room"),
            Self::Neutral => Some("Neutral Room"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomThemePolicy {
    #[default]
    KeepAuto,
    ForceDark,
    ForceLight,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomLightConfig {
    pub mode: RoomLightMode,
    pub default_preset: RoomLightMode,
    pub auto_reset_at_dawn: bool,
    pub warm_evening_kelvin: u32,
    pub warm_night_kelvin: u32,
    pub warm_overcast_kelvin: u32,
    pub warm_brightness_factor: f64,
    pub warm_night_brightness_factor: f64,
    pub warm_theme: RoomThemePolicy,
    pub neutral_evening_kelvin: u32,
    pub neutral_night_kelvin: u32,
    pub neutral_overcast_kelvin: u32,
    pub neutral_brightness_factor: f64,
    pub neutral_night_brightness_factor: f64,
    pub neutral_theme: RoomThemePolicy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PauseConfig {
    pub pause_on_fullscreen: bool,
    pub pause_on_game_paths: bool,
    pub boost_ddc_on_pause: bool,
    pub game_kelvin: u32,
    pub game_brightness_factor: f64,
    pub freeze_ddc_on_pause: bool,
    pub excluded_processes: Vec<String>,
    pub excluded_path_fragments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DdcConfig {
    pub enabled: bool,
    pub sunny_brightness: u8,
    pub overcast_brightness: u8,
    pub night_brightness: u8,
    pub min_delta_percent: u8,
    pub min_command_spacing_ms: u32,
    pub monitors: Vec<MonitorDdcOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorDdcOverride {
    pub id: String,
    pub friendly_name: String,
    pub enabled: bool,
    pub min_brightness: u8,
    pub max_brightness: u8,
    pub offset: i16,
}

// Config Default is derived above.

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            evaluation_interval_secs: 60,
            log_level: "info".to_string(),
        }
    }
}

impl Default for LocationConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            latitude: 52.2297,
            longitude: 21.0122,
            auto_detect: false,
        }
    }
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            refresh_interval_minutes: 150,
            enable_imgw_poland: true,
            dark_threshold_lux: 4500.0,
            light_threshold_lux: 8000.0,
            debounce_minutes: 10,
        }
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            mode: ThemeMode::Auto,
            affect_apps: true,
            affect_system: true,
            light_wallpaper: String::new(),
            dark_wallpaper: String::new(),
        }
    }
}

impl Default for CircadianConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            day_kelvin: 6500,
            overcast_day_kelvin: 5800,
            twilight_kelvin: 3600,
            presleep_kelvin: 2700,
            night_kelvin: 2100,
            sleep_time: "23:00".to_string(),
            wake_time: "07:00".to_string(),
            dlmo_lead_minutes: 180,
            golden_hour_elevation_deg: 6.0,
            ramp_duration_ms: 3000,
            min_kelvin_delta: 30,
        }
    }
}

impl Default for RoomLightConfig {
    fn default() -> Self {
        Self {
            mode: RoomLightMode::Off,
            default_preset: RoomLightMode::Warm,
            auto_reset_at_dawn: true,
            warm_evening_kelvin: 3800,
            warm_night_kelvin: 3300,
            warm_overcast_kelvin: 4600,
            warm_brightness_factor: 0.50,
            warm_night_brightness_factor: 0.42,
            warm_theme: RoomThemePolicy::KeepAuto,
            neutral_evening_kelvin: 4800,
            neutral_night_kelvin: 4200,
            neutral_overcast_kelvin: 5400,
            neutral_brightness_factor: 0.65,
            neutral_night_brightness_factor: 0.55,
            neutral_theme: RoomThemePolicy::ForceLight,
        }
    }
}

impl Default for PauseConfig {
    fn default() -> Self {
        Self {
            pause_on_fullscreen: true,
            pause_on_game_paths: true,
            boost_ddc_on_pause: true,
            game_kelvin: 5600,
            game_brightness_factor: 0.65,
            freeze_ddc_on_pause: true,
            excluded_processes: vec![
                "Photoshop.exe".to_string(),
                "Lightroom.exe".to_string(),
                "Resolve.exe".to_string(),
            ],
            excluded_path_fragments: vec![
                "\\games\\".to_string(),
                "\\steamapps\\common\\".to_string(),
                "\\epic games\\".to_string(),
                "\\riot games\\".to_string(),
                "\\gog galaxy\\games\\".to_string(),
                "\\ubisoft game launcher\\games\\".to_string(),
                "\\ea games\\".to_string(),
                "\\origin games\\".to_string(),
                "\\xboxgames\\".to_string(),
                "\\battle.net\\".to_string(),
            ],
        }
    }
}

impl Default for DdcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sunny_brightness: 85,
            overcast_brightness: 48,
            night_brightness: 20,
            min_delta_percent: 2,
            min_command_spacing_ms: 60,
            monitors: Vec::new(),
        }
    }
}

impl Default for MonitorDdcOverride {
    fn default() -> Self {
        Self {
            id: String::new(),
            friendly_name: String::new(),
            enabled: true,
            min_brightness: 10,
            max_brightness: 100,
            offset: 0,
        }
    }
}

impl Config {
    /// Clamps configuration invariants so corrupted or extreme user values
    /// never cause divide-by-zero, inverted hysteresis, or I2C flooding.
    pub fn sanitize(&mut self) {
        self.general.evaluation_interval_secs =
            self.general.evaluation_interval_secs.clamp(10, 900);
        if !self.location.latitude.is_finite() {
            self.location.latitude = 52.2297;
        } else {
            self.location.latitude = self.location.latitude.clamp(-89.9, 89.9);
        }
        if !self.location.longitude.is_finite() {
            self.location.longitude = 21.0122;
        } else {
            self.location.longitude = self.location.longitude.clamp(-180.0, 180.0);
        }

        self.weather.refresh_interval_minutes =
            self.weather.refresh_interval_minutes.clamp(15, 720);
        if !self.weather.dark_threshold_lux.is_finite() || self.weather.dark_threshold_lux < 100.0 {
            self.weather.dark_threshold_lux = 4500.0;
        }
        if !self.weather.light_threshold_lux.is_finite()
            || self.weather.light_threshold_lux <= self.weather.dark_threshold_lux + 500.0
        {
            self.weather.light_threshold_lux = self.weather.dark_threshold_lux + 2000.0;
        }
        self.weather.debounce_minutes = self.weather.debounce_minutes.clamp(1, 120);

        self.circadian.day_kelvin = self.circadian.day_kelvin.clamp(1800, 6500);
        self.circadian.overcast_day_kelvin = self
            .circadian
            .overcast_day_kelvin
            .clamp(1800, self.circadian.day_kelvin);
        self.circadian.twilight_kelvin = self
            .circadian
            .twilight_kelvin
            .clamp(1800, self.circadian.day_kelvin);
        self.circadian.presleep_kelvin = self
            .circadian
            .presleep_kelvin
            .clamp(1800, self.circadian.twilight_kelvin);
        self.circadian.night_kelvin = self
            .circadian
            .night_kelvin
            .clamp(1800, self.circadian.presleep_kelvin);
        self.circadian.dlmo_lead_minutes = self.circadian.dlmo_lead_minutes.clamp(30, 360);
        if !self.circadian.golden_hour_elevation_deg.is_finite() {
            self.circadian.golden_hour_elevation_deg = 6.0;
        } else {
            self.circadian.golden_hour_elevation_deg =
                self.circadian.golden_hour_elevation_deg.clamp(2.0, 15.0);
        }
        self.circadian.ramp_duration_ms = self.circadian.ramp_duration_ms.clamp(200, 15_000);
        self.circadian.min_kelvin_delta = self.circadian.min_kelvin_delta.clamp(5, 500);

        if self.room_light.default_preset == RoomLightMode::Off {
            self.room_light.default_preset = RoomLightMode::Warm;
        }
        self.room_light.warm_evening_kelvin = self.room_light.warm_evening_kelvin.clamp(2500, 6000);
        self.room_light.warm_night_kelvin = self
            .room_light
            .warm_night_kelvin
            .clamp(2500, self.room_light.warm_evening_kelvin);
        self.room_light.warm_overcast_kelvin = self
            .room_light
            .warm_overcast_kelvin
            .clamp(self.room_light.warm_evening_kelvin, 6500);
        if !self.room_light.warm_brightness_factor.is_finite() {
            self.room_light.warm_brightness_factor = 0.50;
        } else {
            self.room_light.warm_brightness_factor =
                self.room_light.warm_brightness_factor.clamp(0.15, 1.0);
        }
        if !self.room_light.warm_night_brightness_factor.is_finite() {
            self.room_light.warm_night_brightness_factor = 0.42;
        } else {
            self.room_light.warm_night_brightness_factor = self
                .room_light
                .warm_night_brightness_factor
                .clamp(0.15, self.room_light.warm_brightness_factor);
        }
        self.room_light.neutral_evening_kelvin =
            self.room_light.neutral_evening_kelvin.clamp(3300, 6500);
        self.room_light.neutral_night_kelvin = self
            .room_light
            .neutral_night_kelvin
            .clamp(3300, self.room_light.neutral_evening_kelvin);
        self.room_light.neutral_overcast_kelvin = self
            .room_light
            .neutral_overcast_kelvin
            .clamp(self.room_light.neutral_evening_kelvin, 6500);
        if !self.room_light.neutral_brightness_factor.is_finite() {
            self.room_light.neutral_brightness_factor = 0.65;
        } else {
            self.room_light.neutral_brightness_factor =
                self.room_light.neutral_brightness_factor.clamp(0.20, 1.0);
        }
        if !self.room_light.neutral_night_brightness_factor.is_finite() {
            self.room_light.neutral_night_brightness_factor = 0.55;
        } else {
            self.room_light.neutral_night_brightness_factor = self
                .room_light
                .neutral_night_brightness_factor
                .clamp(0.20, self.room_light.neutral_brightness_factor);
        }

        self.pause.game_kelvin = self.pause.game_kelvin.clamp(3500, 6500);
        if !self.pause.game_brightness_factor.is_finite() {
            self.pause.game_brightness_factor = 0.65;
        } else {
            self.pause.game_brightness_factor = self.pause.game_brightness_factor.clamp(0.0, 1.0);
        }

        self.ddc.sunny_brightness = self.ddc.sunny_brightness.min(100);
        self.ddc.overcast_brightness = self
            .ddc
            .overcast_brightness
            .min(self.ddc.sunny_brightness.max(1));
        self.ddc.night_brightness = self
            .ddc
            .night_brightness
            .min(self.ddc.overcast_brightness.max(1));
        self.ddc.min_delta_percent = self.ddc.min_delta_percent.clamp(1, 25);
        self.ddc.min_command_spacing_ms = self.ddc.min_command_spacing_ms.clamp(50, 2000);

        for m in &mut self.ddc.monitors {
            m.min_brightness = m.min_brightness.min(100);
            m.max_brightness = m.max_brightness.clamp(m.min_brightness, 100);
            m.offset = m.offset.clamp(-50, 50);
        }
    }

    /// Parses `sleep_time` (`HH:MM`), falling back to `23:00` on invalid input.
    pub fn sleep_naive_time(&self) -> NaiveTime {
        parse_hhmm(&self.circadian.sleep_time)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(23, 0, 0).unwrap_or_default())
    }

    /// Parses `wake_time` (`HH:MM`), falling back to `07:00` on invalid input.
    pub fn wake_naive_time(&self) -> NaiveTime {
        parse_hhmm(&self.circadian.wake_time)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(7, 0, 0).unwrap_or_default())
    }

    /// Matches a monitor override by exact or case-insensitive substring match against `stable_id`.
    pub fn find_monitor_override(
        &self,
        stable_id: &str,
        friendly_name: &str,
    ) -> Option<&MonitorDdcOverride> {
        let id_lower = stable_id.to_ascii_lowercase();
        let name_lower = friendly_name.to_ascii_lowercase();
        self.ddc.monitors.iter().find(|m| {
            let pat = m.id.trim().to_ascii_lowercase();
            let fname = m.friendly_name.trim().to_ascii_lowercase();
            (!pat.is_empty() && id_lower.contains(&pat))
                || (!fname.is_empty() && name_lower == fname)
        })
    }

    /// Inserts or updates a per-monitor DDC override in-place.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn upsert_monitor_override(&mut self, ov: MonitorDdcOverride) {
        let id_lower = ov.id.trim().to_ascii_lowercase();
        let name_lower = ov.friendly_name.trim().to_ascii_lowercase();
        if let Some(existing) = self.ddc.monitors.iter_mut().find(|m| {
            let pat = m.id.trim().to_ascii_lowercase();
            let fname = m.friendly_name.trim().to_ascii_lowercase();
            (!pat.is_empty() && (id_lower.contains(&pat) || pat.contains(&id_lower)))
                || (!fname.is_empty() && fname == name_lower)
        }) {
            *existing = ov;
        } else {
            self.ddc.monitors.push(ov);
        }
    }
}

/// Persists `cfg` to disk as formatted TOML.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn save_config_at(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body =
        toml::to_string_pretty(cfg).map_err(|e| format!("Failed to serialize config: {e}"))?;
    fs::write(path, body).map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

/// Parses `HH:MM` (or `H:MM`) into `NaiveTime`.
pub fn parse_hhmm(raw: &str) -> Option<NaiveTime> {
    let trimmed = raw.trim();
    NaiveTime::parse_from_str(trimmed, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(trimmed, "%-H:%M"))
        .ok()
}

/// Returns the platform-appropriate `config.toml` path:
/// - Windows: `%APPDATA%\LumaSync\config.toml`
/// - macOS: `~/Library/Application Support/LumaSync/config.toml`
/// - Linux: `$XDG_CONFIG_HOME/lumasync/config.toml` (or `~/.config/lumasync/config.toml`)
pub fn default_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("LumaSync").join("config.toml")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        home.join("Library")
            .join("Application Support")
            .join("LumaSync")
            .join("config.toml")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join(".config")
            });
        base.join("lumasync").join("config.toml")
    }
}

/// Returns the platform-appropriate cache directory:
/// - Windows: `%LOCALAPPDATA%\LumaSync`
/// - macOS: `~/Library/Caches/LumaSync`
/// - Linux: `$XDG_CACHE_HOME/lumasync` (or `~/.cache/lumasync`)
pub fn default_cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("LumaSync")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        home.join("Library").join("Caches").join("LumaSync")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join(".cache")
            });
        base.join("lumasync")
    }
}

/// Loads `config.toml` from `path`, creating a commented default template if missing.
/// On parse failure, preserves the broken file untouched and returns `(Config::default(), Some(err))`.
pub fn load_or_create_at(path: &Path) -> (Config, Option<String>) {
    match fs::read_to_string(path) {
        Ok(content) => match toml::from_str::<Config>(&content) {
            Ok(mut cfg) => {
                cfg.sanitize();
                (cfg, None)
            }
            Err(err) => {
                let msg = format!("Failed to parse {}: {err}; using defaults", path.display());
                (Config::default(), Some(msg))
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let write_err = fs::write(path, DEFAULT_CONFIG_TEMPLATE)
                .err()
                .map(|e| format!("Could not write default config at {}: {e}", path.display()));
            (Config::default(), write_err)
        }
        Err(err) => {
            let msg = format!("Failed to read {}: {err}; using defaults", path.display());
            (Config::default(), Some(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config_path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("lumasync_cfg_{}_{}", std::process::id(), name))
            .join("config.toml")
    }

    #[test]
    fn creates_default_config_when_missing_and_parses_template() {
        let path = temp_config_path("create");
        let _ = fs::remove_dir_all(path.parent().unwrap());

        let (cfg, err) = load_or_create_at(&path);
        assert!(err.is_none(), "unexpected error: {err:?}");
        assert!(path.exists());
        assert_eq!(cfg, Config::default());

        // Re-reading the generated template must succeed cleanly.
        let (reloaded, err2) = load_or_create_at(&path);
        assert!(err2.is_none());
        assert_eq!(reloaded, Config::default());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn malformed_config_preserves_file_and_returns_defaults() {
        let path = temp_config_path("malformed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let broken = "[weather\nthis is not valid toml = = =";
        fs::write(&path, broken).unwrap();

        let (cfg, err) = load_or_create_at(&path);
        assert!(err.is_some());
        assert_eq!(cfg, Config::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partial_config_uses_defaults_and_sanitizes_invariants() {
        let raw = r#"
            [weather]
            dark_threshold_lux = 5000.0
            light_threshold_lux = 3000.0

            [ddc]
            min_command_spacing_ms = 10
            sunny_brightness = 90
            overcast_brightness = 95
        "#;
        let mut cfg: Config = toml::from_str(raw).unwrap();
        cfg.sanitize();
        assert!(cfg.weather.light_threshold_lux > cfg.weather.dark_threshold_lux);
        assert_eq!(cfg.ddc.min_command_spacing_ms, 50);
        assert!(cfg.ddc.overcast_brightness <= cfg.ddc.sunny_brightness);
        assert_eq!(cfg.location.latitude, 52.2297);
    }

    #[test]
    fn sleep_and_wake_times_parse_cleanly() {
        let mut cfg = Config::default();
        assert_eq!(
            cfg.sleep_naive_time(),
            NaiveTime::from_hms_opt(23, 0, 0).unwrap()
        );
        assert_eq!(
            cfg.wake_naive_time(),
            NaiveTime::from_hms_opt(7, 0, 0).unwrap()
        );
        cfg.circadian.sleep_time = "invalid".to_string();
        assert_eq!(
            cfg.sleep_naive_time(),
            NaiveTime::from_hms_opt(23, 0, 0).unwrap()
        );
    }

    #[test]
    fn legacy_config_without_room_light_loads_defaults_and_sanitizes() {
        let legacy = r#"
            [circadian]
            presleep_kelvin = 2700
            night_kelvin = 2100
            sleep_time = "23:30"
        "#;
        let mut cfg: Config = toml::from_str(legacy).unwrap();
        cfg.sanitize();
        assert_eq!(cfg.circadian.dlmo_lead_minutes, 180);
        assert_eq!(cfg.circadian.golden_hour_elevation_deg, 6.0);
        assert_eq!(cfg.room_light, RoomLightConfig::default());

        let broken_room = r#"
            [circadian]
            dlmo_lead_minutes = 5
            golden_hour_elevation_deg = 45.0

            [room_light]
            default_preset = "off"
            warm_evening_kelvin = 3000
            warm_night_kelvin = 3500
            warm_overcast_kelvin = 2800
            warm_brightness_factor = 0.05
            warm_night_brightness_factor = 0.90
            neutral_evening_kelvin = 2000
            neutral_night_kelvin = 5000
            neutral_brightness_factor = 0.10
            neutral_night_brightness_factor = 0.80
        "#;
        let mut cfg2: Config = toml::from_str(broken_room).unwrap();
        cfg2.sanitize();
        assert_eq!(cfg2.circadian.dlmo_lead_minutes, 30);
        assert_eq!(cfg2.circadian.golden_hour_elevation_deg, 15.0);
        assert_eq!(cfg2.room_light.default_preset, RoomLightMode::Warm);
        assert!(cfg2.room_light.warm_night_kelvin <= cfg2.room_light.warm_evening_kelvin);
        assert!(cfg2.room_light.warm_overcast_kelvin >= cfg2.room_light.warm_evening_kelvin);
        assert!(
            cfg2.room_light.warm_night_brightness_factor <= cfg2.room_light.warm_brightness_factor
        );
        assert_eq!(cfg2.room_light.neutral_evening_kelvin, 3300);
        assert!(cfg2.room_light.neutral_night_kelvin <= cfg2.room_light.neutral_evening_kelvin);
        assert!(
            cfg2.room_light.neutral_night_brightness_factor
                <= cfg2.room_light.neutral_brightness_factor
        );
    }
}
