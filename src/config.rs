//! Configuration schema, `%APPDATA%\LumaSync\config.toml` loader,
//! auto-generation, invariant clamping, and malformed-file recovery.

use std::fs::{self, File};
use std::io::Write;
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
hotkey = "Ctrl+Alt+L"                  # Global Windows toggle hotkey ("" to disable)
schedule_enabled = false               # Optional automatic evening room-light window
schedule_start = "17:00"               # Local HH:MM when schedule turns Light Room Mode on
schedule_end = "23:00"                 # Local HH:MM when schedule returns to Dark Room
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
per_monitor = true                     # Isolate game/fullscreen/excluded pause to that monitor only
unpause_delay_secs = 8                 # Hold pause across brief alt-tabs / second-monitor clicks (0-120s)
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
software_dim_unsupported = false       # Opt-in software LUT dimming for non-DDC monitors
software_dim_min = 0.60                # Minimum LUT luminance scalar at night (0.45-0.95)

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
    #[serde(default, skip_serializing)]
    pub(crate) room_light_enabled: Option<bool>,
    #[serde(default, skip_serializing)]
    pub(crate) room_light_start: Option<String>,
    #[serde(default, skip_serializing)]
    pub(crate) room_light_end: Option<String>,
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
    pub hotkey: String,
    pub schedule_enabled: bool,
    pub schedule_start: String,
    pub schedule_end: String,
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
    pub per_monitor: bool,
    pub unpause_delay_secs: u32,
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
    pub software_dim_unsupported: bool,
    pub software_dim_min: f64,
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
            room_light_enabled: None,
            room_light_start: None,
            room_light_end: None,
        }
    }
}

impl Default for RoomLightConfig {
    fn default() -> Self {
        Self {
            mode: RoomLightMode::Off,
            default_preset: RoomLightMode::Warm,
            auto_reset_at_dawn: true,
            hotkey: "Ctrl+Alt+L".to_string(),
            schedule_enabled: false,
            schedule_start: "17:00".to_string(),
            schedule_end: "23:00".to_string(),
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
            per_monitor: true,
            unpause_delay_secs: 8,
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
            software_dim_unsupported: false,
            software_dim_min: 0.60,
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

        self.pause.unpause_delay_secs = self.pause.unpause_delay_secs.min(120);
        self.pause.game_kelvin = self.pause.game_kelvin.clamp(3500, 6500);
        if !self.pause.game_brightness_factor.is_finite() {
            self.pause.game_brightness_factor = 0.65;
        } else {
            self.pause.game_brightness_factor = self.pause.game_brightness_factor.clamp(0.0, 1.0);
        }

        // Clear transient deserialization-only legacy fields so PartialEq matches Config::default().
        self.circadian.room_light_enabled = None;
        self.circadian.room_light_start = None;
        self.circadian.room_light_end = None;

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
        if !self.ddc.software_dim_min.is_finite() {
            self.ddc.software_dim_min = 0.60;
        } else {
            self.ddc.software_dim_min = self.ddc.software_dim_min.clamp(0.45, 0.95);
        }

        for m in &mut self.ddc.monitors {
            m.min_brightness = m.min_brightness.min(100);
            m.max_brightness = m.max_brightness.clamp(m.min_brightness, 100);
            m.offset = m.offset.clamp(-50, 50);
        }
    }

    fn migrate_legacy_fields(&mut self, has_room_light_section: bool) {
        if has_room_light_section {
            return;
        }
        if self.circadian.room_light_enabled == Some(true) {
            self.room_light.schedule_enabled = true;
        }
        if let Some(ref s) = self.circadian.room_light_start
            && parse_hhmm(s).is_some()
        {
            self.room_light.schedule_start = s.trim().to_string();
        }
        if let Some(ref e) = self.circadian.room_light_end
            && parse_hhmm(e).is_some()
        {
            self.room_light.schedule_end = e.trim().to_string();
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

    /// Parses `room_light.schedule_start` (`HH:MM`), falling back to `17:00`.
    pub fn room_schedule_start(&self) -> NaiveTime {
        parse_hhmm(&self.room_light.schedule_start)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(17, 0, 0).unwrap_or_default())
    }

    /// Parses `room_light.schedule_end` (`HH:MM`), falling back to `23:00`.
    pub fn room_schedule_end(&self) -> NaiveTime {
        parse_hhmm(&self.room_light.schedule_end)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(23, 0, 0).unwrap_or_default())
    }

    /// Returns `true` when `local_time` falls inside `[schedule_start, schedule_end)`,
    /// handling both same-day windows (e.g. `17:00..23:00`) and overnight windows (`18:00..02:00`).
    pub fn is_in_room_schedule(&self, local_time: NaiveTime) -> bool {
        let start = self.room_schedule_start();
        let end = self.room_schedule_end();
        if start == end {
            return false;
        }
        if start < end {
            local_time >= start && local_time < end
        } else {
            local_time >= start || local_time < end
        }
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

    /// Calibrates a monitor's Day Max (`max_brightness`) while preserving any existing
    /// custom `min_brightness` (if `< max_b`) and `offset`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn calibrate_monitor_day_max(
        &mut self,
        id: String,
        friendly_name: String,
        current_pct: u8,
    ) {
        let max_b = current_pct.clamp(10, 100);
        let id_lower = id.trim().to_ascii_lowercase();
        let name_lower = friendly_name.trim().to_ascii_lowercase();
        if let Some(existing) = self.ddc.monitors.iter_mut().find(|m| {
            let pat = m.id.trim().to_ascii_lowercase();
            let fname = m.friendly_name.trim().to_ascii_lowercase();
            (!pat.is_empty() && (id_lower.contains(&pat) || pat.contains(&id_lower)))
                || (!fname.is_empty() && fname == name_lower)
        }) {
            existing.id = id;
            existing.friendly_name = friendly_name;
            existing.enabled = true;
            existing.max_brightness = max_b;
            if existing.min_brightness >= max_b {
                existing.min_brightness = (max_b / 5).clamp(1, max_b);
            }
        } else {
            let min_b = (max_b / 5).clamp(5, max_b);
            self.ddc.monitors.push(MonitorDdcOverride {
                id,
                friendly_name,
                enabled: true,
                min_brightness: min_b,
                max_brightness: max_b,
                offset: 0,
            });
        }
    }

    /// Calibrates a monitor's Night Min (`min_brightness`) while preserving any existing
    /// custom `max_brightness` (if `> min_b`) and `offset`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn calibrate_monitor_night_min(
        &mut self,
        id: String,
        friendly_name: String,
        current_pct: u8,
    ) {
        let min_b = current_pct.min(95);
        let id_lower = id.trim().to_ascii_lowercase();
        let name_lower = friendly_name.trim().to_ascii_lowercase();
        if let Some(existing) = self.ddc.monitors.iter_mut().find(|m| {
            let pat = m.id.trim().to_ascii_lowercase();
            let fname = m.friendly_name.trim().to_ascii_lowercase();
            (!pat.is_empty() && (id_lower.contains(&pat) || pat.contains(&id_lower)))
                || (!fname.is_empty() && fname == name_lower)
        }) {
            existing.id = id;
            existing.friendly_name = friendly_name;
            existing.enabled = true;
            existing.min_brightness = min_b;
            if existing.max_brightness <= min_b {
                existing.max_brightness = min_b.saturating_add(10).min(100);
            }
        } else {
            let max_b = min_b.saturating_mul(4).clamp(min_b.saturating_add(10), 100);
            self.ddc.monitors.push(MonitorDdcOverride {
                id,
                friendly_name,
                enabled: true,
                min_brightness: min_b,
                max_brightness: max_b,
                offset: 0,
            });
        }
    }
}

/// Parses a human-readable hotkey string like `"Ctrl+Alt+L"` or `"Ctrl+Shift+F9"`
/// into Win32 `(modifiers_with_norepeat, vk_code)`. Returns `None` if empty or invalid.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_hotkey_spec(spec: &str) -> Option<(u32, u32)> {
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_WIN: u32 = 0x0008;
    const MOD_NOREPEAT: u32 = 0x4000;

    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut mods: u32 = 0;
    let mut vk: Option<u32> = None;

    for raw_part in trimmed.split('+') {
        let part = raw_part.trim().to_ascii_uppercase();
        if part.is_empty() {
            return None;
        }
        match part.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" | "SUPER" => mods |= MOD_WIN,
            key => {
                if vk.is_some() {
                    return None;
                }
                let code = if key.len() == 1 {
                    let b = key.as_bytes()[0];
                    if b.is_ascii_uppercase() || b.is_ascii_digit() {
                        Some(u32::from(b))
                    } else {
                        None
                    }
                } else if let Some(num) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
                    && (1..=12).contains(&num)
                {
                    // VK_F1 = 0x70 .. VK_F12 = 0x7B
                    Some(0x6F + num)
                } else {
                    None
                }?;
                vk = Some(code);
            }
        }
    }

    // Require at least one modifier so we never hijack a bare typing key globally.
    if mods == 0 {
        return None;
    }
    vk.map(|code| (mods | MOD_NOREPEAT, code))
}

/// Atomically persists `cfg` to disk as formatted TOML (`<file>.tmp` -> `sync_all` -> `rename`),
/// ensuring a sudden crash or power loss never leaves a truncated `config.toml`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn save_config_at(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body =
        toml::to_string_pretty(cfg).map_err(|e| format!("Failed to serialize config: {e}"))?;

    let tmp_name = path
        .file_name()
        .map(|n| format!("{}.tmp", n.to_string_lossy()))
        .unwrap_or_else(|| "config.toml.tmp".to_string());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to write temp config {}: {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to atomically replace {}: {err}",
            path.display()
        ));
    }

    Ok(())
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
                cfg.migrate_legacy_fields(content.contains("[room_light]"));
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

    #[test]
    fn atomic_save_replaces_config_without_leaving_tmp_file() {
        let path = temp_config_path("atomic_save");
        let _ = fs::remove_dir_all(path.parent().unwrap());

        let mut cfg = Config::default();
        cfg.room_light.default_preset = RoomLightMode::Neutral;
        cfg.room_light.schedule_enabled = true;

        save_config_at(&path, &cfg).expect("first atomic save");
        assert!(path.exists());
        assert!(!path.with_file_name("config.toml.tmp").exists());

        cfg.room_light.schedule_start = "18:30".to_string();
        save_config_at(&path, &cfg).expect("overwrite atomic save");
        assert!(!path.with_file_name("config.toml.tmp").exists());

        let (reloaded, err) = load_or_create_at(&path);
        assert!(err.is_none());
        assert_eq!(reloaded.room_light.default_preset, RoomLightMode::Neutral);
        assert!(reloaded.room_light.schedule_enabled);
        assert_eq!(reloaded.room_light.schedule_start, "18:30");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn hotkey_parser_validates_modifiers_and_keys() {
        // Ctrl (0x2) | Alt (0x1) | NoRepeat (0x4000) + 'L' (0x4C)
        assert_eq!(parse_hotkey_spec("Ctrl+Alt+L"), Some((0x4003, b'L' as u32)));
        assert_eq!(
            parse_hotkey_spec(" ctrl + shift + f9 "),
            Some((0x4006, 0x78))
        );
        assert_eq!(parse_hotkey_spec("Win+Alt+1"), Some((0x4009, b'1' as u32)));
        assert_eq!(parse_hotkey_spec(""), None);
        assert_eq!(parse_hotkey_spec("L"), None); // bare key rejected
        assert_eq!(parse_hotkey_spec("Ctrl+Alt+F13"), None);
        assert_eq!(parse_hotkey_spec("Ctrl+Alt"), None);
    }

    #[test]
    fn room_schedule_handles_same_day_and_overnight_windows() {
        let mut cfg = Config::default();
        cfg.room_light.schedule_start = "17:00".to_string();
        cfg.room_light.schedule_end = "23:00".to_string();
        assert!(!cfg.is_in_room_schedule(NaiveTime::from_hms_opt(16, 59, 0).unwrap()));
        assert!(cfg.is_in_room_schedule(NaiveTime::from_hms_opt(17, 0, 0).unwrap()));
        assert!(cfg.is_in_room_schedule(NaiveTime::from_hms_opt(22, 59, 0).unwrap()));
        assert!(!cfg.is_in_room_schedule(NaiveTime::from_hms_opt(23, 0, 0).unwrap()));

        // Overnight window 18:00..02:00
        cfg.room_light.schedule_start = "18:00".to_string();
        cfg.room_light.schedule_end = "02:00".to_string();
        assert!(cfg.is_in_room_schedule(NaiveTime::from_hms_opt(23, 30, 0).unwrap()));
        assert!(cfg.is_in_room_schedule(NaiveTime::from_hms_opt(1, 30, 0).unwrap()));
        assert!(!cfg.is_in_room_schedule(NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
    }

    #[test]
    fn day_max_and_night_min_calibration_preserve_companion_bounds() {
        let mut cfg = Config::default();
        cfg.calibrate_monitor_day_max("id-1".into(), "LG HDR 4K".into(), 20);
        assert_eq!(cfg.ddc.monitors[0].max_brightness, 20);
        assert_eq!(cfg.ddc.monitors[0].min_brightness, 5);

        cfg.ddc.monitors[0].offset = 3;
        cfg.calibrate_monitor_night_min("id-1".into(), "LG HDR 4K".into(), 7);
        assert_eq!(cfg.ddc.monitors[0].min_brightness, 7);
        assert_eq!(cfg.ddc.monitors[0].max_brightness, 20);
        assert_eq!(cfg.ddc.monitors[0].offset, 3);

        cfg.calibrate_monitor_day_max("id-1".into(), "LG HDR 4K".into(), 25);
        assert_eq!(cfg.ddc.monitors[0].min_brightness, 7);
        assert_eq!(cfg.ddc.monitors[0].max_brightness, 25);
        assert_eq!(cfg.ddc.monitors[0].offset, 3);
    }

    #[test]
    fn legacy_circadian_room_light_keys_migrate_only_without_room_light_section() {
        let dir = temp_config_path("legacy_migrate");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
        fs::create_dir_all(dir.parent().unwrap()).unwrap();

        let legacy_toml = r#"
[circadian]
enabled = true
room_light_enabled = true
room_light_kelvin = 2700
room_light_start = "17:00"
room_light_end = "23:00"

[pause]
unpause_delay_secs = 999
"#;
        fs::write(&dir, legacy_toml).unwrap();
        let (cfg, err) = load_or_create_at(&dir);
        assert!(err.is_none());
        assert!(cfg.room_light.schedule_enabled);
        assert_eq!(cfg.room_light.schedule_start, "17:00");
        assert_eq!(cfg.room_light.schedule_end, "23:00");
        assert_eq!(cfg.pause.unpause_delay_secs, 120);
        assert!(cfg.pause.per_monitor);

        // When explicit [room_light] section exists, legacy [circadian] keys must NOT override it.
        let explicit_toml = r#"
[circadian]
room_light_enabled = true
room_light_start = "17:00"
room_light_end = "23:00"

[room_light]
schedule_enabled = false
schedule_start = "19:00"
schedule_end = "22:30"
"#;
        fs::write(&dir, explicit_toml).unwrap();
        let (cfg2, err2) = load_or_create_at(&dir);
        assert!(err2.is_none());
        assert!(!cfg2.room_light.schedule_enabled);
        assert_eq!(cfg2.room_light.schedule_start, "19:00");
        assert_eq!(cfg2.room_light.schedule_end, "22:30");

        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }
}
